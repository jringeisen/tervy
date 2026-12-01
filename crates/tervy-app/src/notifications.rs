//! Desktop notifications through UNUserNotificationCenter.
//!
//! Only a bundled app has a notification identity; `cargo run` binaries have
//! no bundle identifier and UNUserNotificationCenter raises for them, so
//! posting is a no-op there. Permission is requested lazily with the first
//! notification, never at launch. Each session uses one request identifier,
//! so a newer notice replaces the older one in Notification Center.
//! Clicking a notice sends its session to the workspace through `clicks`.
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread as _, MainThreadMarker, define_class, msg_send};
use objc2_foundation::{NSBundle, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use std::sync::OnceLock;
use tervy_core::notify::{Notice, NoticeKind};
use tervy_core::supervisor::SessionId;

const PREFIX: &str = "tervy-session-";
static CLICKS: OnceLock<async_channel::Sender<SessionId>> = OnceLock::new();

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "TervyNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Without this, macOS hides notifications while Tervy is frontmost.
        /// The workspace already skipped the session you are looking at.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            handler.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            handler: &block2::DynBlock<dyn Fn()>,
        ) {
            let identifier = response.notification().request().identifier().to_string();
            if let Some(id) = session_from_identifier(&identifier)
                && let Some(clicks) = CLICKS.get()
            {
                let _ = clicks.try_send(id);
            }
            handler.call(());
        }
    }
);

fn session_from_identifier(identifier: &str) -> Option<SessionId> {
    identifier.strip_prefix(PREFIX)?.parse().ok().map(SessionId)
}

fn bundled() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

/// Install the delegate once, on the main thread. Returns the click stream.
pub fn init() -> Option<async_channel::Receiver<SessionId>> {
    MainThreadMarker::new()?;
    if !bundled() || CLICKS.get().is_some() {
        return None;
    }
    let (sender, receiver) = async_channel::bounded(16);
    CLICKS.set(sender).ok()?;
    let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
    let center = UNUserNotificationCenter::currentNotificationCenter();
    center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    // The center holds its delegate weakly; it lives for the whole app.
    std::mem::forget(delegate);
    // Session ids restart each launch, so an old notice would open the
    // wrong session if clicked.
    center.removeAllDeliveredNotifications();
    tracing::info!("notification delegate installed");
    Some(receiver)
}

/// Post a notice, asking for permission first if macOS has not asked yet.
pub fn post(notice: &Notice) {
    if !bundled() {
        tracing::debug!(title = %notice.title, "notification skipped: not a bundled app");
        return;
    }
    let identifier = format!("{PREFIX}{}", notice.session.0);
    let title = notice.title.clone();
    let body = notice.body.clone();
    let sound = !matches!(
        notice.kind,
        NoticeKind::AgentFinished | NoticeKind::ProcessRecovered
    );
    let center = UNUserNotificationCenter::currentNotificationCenter();
    // After the first decision this answers immediately without prompting.
    let completion = block2::RcBlock::new(
        move |granted: objc2::runtime::Bool, error: *mut objc2_foundation::NSError| {
            // SAFETY: a nullable NSError the system keeps alive for this call.
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::warn!(error = %error.localizedDescription(), "notification authorization failed");
            }
            if !granted.as_bool() {
                tracing::info!("notification not shown: permission denied in System Settings");
                return;
            }
            let content = UNMutableNotificationContent::new();
            content.setTitle(&NSString::from_str(&title));
            content.setBody(&NSString::from_str(&body));
            if sound {
                content.setSound(Some(&UNNotificationSound::defaultSound()));
            }
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &NSString::from_str(&identifier),
                &content,
                None,
            );
            let added = block2::RcBlock::new(|error: *mut objc2_foundation::NSError| {
                // SAFETY: as above.
                if let Some(error) = unsafe { error.as_ref() } {
                    tracing::warn!(error = %error.localizedDescription(), "notification not posted");
                }
            });
            UNUserNotificationCenter::currentNotificationCenter()
                .addNotificationRequest_withCompletionHandler(&request, Some(&added));
        },
    );
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &completion,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_round_trip_and_reject_foreign_ones() {
        assert_eq!(
            session_from_identifier("tervy-session-42"),
            Some(SessionId(42))
        );
        assert_eq!(session_from_identifier("tervy-session-x"), None);
        assert_eq!(session_from_identifier("other-42"), None);
        // Not bundled under `cargo test`: posting must be a harmless no-op.
        assert!(!bundled());
        post(&Notice {
            session: SessionId(1),
            kind: NoticeKind::AgentFinished,
            title: "t".into(),
            body: "b".into(),
        });
    }

    /// Debug builds never reach `init()`, so check the class itself here.
    #[test]
    fn delegate_class_registers_and_answers_both_callbacks() {
        use objc2::runtime::ProtocolObject;
        use objc2::{ClassType, ProtocolType, sel};
        let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
        for selector in [
            sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
            sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:),
        ] {
            assert!(delegate.respondsToSelector(selector), "{selector:?}");
        }
        let protocol = <dyn UNUserNotificationCenterDelegate>::protocol().unwrap();
        assert!(Delegate::class().conforms_to(protocol));
        let _: &ProtocolObject<dyn UNUserNotificationCenterDelegate> =
            ProtocolObject::from_ref(&*delegate);
    }
}
