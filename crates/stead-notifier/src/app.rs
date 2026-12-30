//! macOS `NSApplication` and `UNUserNotificationCenter` host implemented with `objc2`.
//!
//! On non-macOS platforms this module stays empty apart from [`run`], which returns an error so the
//! crate builds and its platform-independent IPC tests run everywhere.

use crate::LaunchArgs;

/// Runs the `Stead Notifier.app` host loop.
#[cfg(not(target_os = "macos"))]
pub fn run(_args: LaunchArgs) -> Result<(), String> {
    Err("Stead Notifier.app is only supported on macOS".to_owned())
}

/// Runs the `Stead Notifier.app` `NSApplication` run loop and `UNUserNotificationCenter` delegate.
#[cfg(target_os = "macos")]
pub fn run(args: LaunchArgs) -> Result<(), String> {
    macos::run(args)
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::BTreeMap;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSOperationQueue, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
        UNNotification, UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
        UNNotificationRequest, UNNotificationResponse, UNNotificationSettings, UNNotificationSound,
        UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use stead_protocol::notifier::NotifierStatus;

    use crate::{
        ClickHandle, LaunchArgs, NotificationBackend, PostRequest, RuntimeConfig,
        USER_INFO_NEEDS_YOU_ID, USER_INFO_OBJECT, USER_INFO_SOCKET_PATH, click_channel,
        decode_click, run_runtime,
    };

    /// How long to wait for non-interactive `UNUserNotificationCenter` completion handlers.
    const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

    /// How long to wait when macOS is displaying the interactive notification permission prompt.
    const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(60);

    /// Wraps a copied `UNUserNotificationCenterDelegate` completion block so it can be moved from
    /// the main thread to a worker thread and dispatched back onto `NSOperationQueue::mainQueue`.
    struct SendCompletion(RcBlock<dyn Fn()>);

    // SAFETY: `UNUserNotificationCenter` completion blocks are heap-copied Objective-C blocks
    // designed to be invoked asynchronously; we only invoke the block back on `mainQueue`.
    unsafe impl Send for SendCompletion {}

    struct DelegateIvars {
        clicks: ClickHandle,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "SteadNotificationDelegate"]
        #[ivars = DelegateIvars]
        struct SteadNotificationDelegate;

        unsafe impl NSObjectProtocol for SteadNotificationDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for SteadNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                completion_handler.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive_response(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &block2::DynBlock<dyn Fn()>,
            ) {
                let action = response.actionIdentifier();
                // SAFETY: `UNNotificationDefaultActionIdentifier` is an immutable system constant.
                let default_action = unsafe { UNNotificationDefaultActionIdentifier };
                if &*action != default_action {
                    completion_handler.call(());
                    return;
                }

                let request = response.notification().request();
                let id = request.identifier().to_string();
                let user_info = extract_user_info(&request.content().userInfo());
                let click = decode_click(id, &user_info);
                let clicks = self.ivars().clicks.clone();

                // Copy the stack/borrowed completion block so click delivery never blocks AppKit's
                // main thread while Steady restarts or acknowledges the click.
                // SAFETY: `completion_handler` is a valid Objective-C block pointer.
                let copied = unsafe { RcBlock::copy(NonNull::from(completion_handler).as_ptr()) };
                let Some(copied) = copied else {
                    let _ = clicks.send_click(click);
                    completion_handler.call(());
                    return;
                };
                let completion = SendCompletion(copied);
                let _ = thread::Builder::new()
                    .name("stead-notifier-click".to_owned())
                    .spawn(move || {
                        let _ = clicks.send_click(click);
                        let slot = Mutex::new(Some(completion));
                        let finish = RcBlock::new(move || {
                            if let Ok(mut guard) = slot.lock()
                                && let Some(done) = guard.take()
                            {
                                done.0.call(());
                            }
                        });
                        // SAFETY: `mainQueue` retains the block and executes it on the main thread.
                        unsafe {
                            NSOperationQueue::mainQueue().addOperationWithBlock(&finish);
                        }
                    });
            }
        }
    );

    impl SteadNotificationDelegate {
        fn new(clicks: ClickHandle) -> Retained<Self> {
            let this = Self::alloc().set_ivars(DelegateIvars { clicks });
            // SAFETY: `NSObject`'s `-init` initializes the superclass cleanly.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct UserNotificationsBackend {
        authorized: AtomicBool,
    }

    impl UserNotificationsBackend {
        fn new() -> Self {
            Self {
                authorized: AtomicBool::new(false),
            }
        }

        fn authorization_status(&self) -> Result<UNAuthorizationStatus, String> {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(Some(tx));
            let block = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
                // SAFETY: macOS passes a valid non-null `UNNotificationSettings` reference for the
                // duration of the callback.
                let status = unsafe { settings.as_ref() }.authorizationStatus();
                if let Ok(mut guard) = tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(status);
                }
            });
            center.getNotificationSettingsWithCompletionHandler(&block);
            rx.recv_timeout(CALLBACK_TIMEOUT)
                .map_err(|_| "timed out querying macOS notification settings".to_owned())
        }

        fn request_authorization(&self) -> Result<bool, String> {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(Some(tx));
            let block = RcBlock::new(move |granted: Bool, error: *mut NSError| {
                let result = if let Some(error) = NonNull::new(error) {
                    // SAFETY: non-null `NSError` is valid for the duration of the callback.
                    let description = unsafe { error.as_ref() }.localizedDescription().to_string();
                    Err(format!(
                        "macOS notification authorization failed: {description}"
                    ))
                } else {
                    Ok(granted.as_bool())
                };
                if let Ok(mut guard) = tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(result);
                }
            });
            let options = UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge;
            center.requestAuthorizationWithOptions_completionHandler(options, &block);
            rx.recv_timeout(AUTHORIZATION_TIMEOUT)
                .map_err(|_| "timed out waiting for macOS notification authorization".to_owned())?
        }

        fn ensure_authorized(&self) -> Result<(), String> {
            if self.authorized.load(Ordering::SeqCst) {
                return Ok(());
            }
            match self.authorization_status()? {
                UNAuthorizationStatus::Authorized
                | UNAuthorizationStatus::Provisional
                | UNAuthorizationStatus::Ephemeral => {
                    self.authorized.store(true, Ordering::SeqCst);
                    Ok(())
                }
                UNAuthorizationStatus::Denied => Err(
                    "notifications are disabled for Stead Notifier in System Settings".to_owned(),
                ),
                _ => {
                    if self.request_authorization()? {
                        self.authorized.store(true, Ordering::SeqCst);
                        Ok(())
                    } else {
                        Err(
                            "notifications are disabled for Stead Notifier in System Settings"
                                .to_owned(),
                        )
                    }
                }
            }
        }
    }

    impl NotificationBackend for UserNotificationsBackend {
        fn status(&self) -> NotifierStatus {
            match self.authorization_status() {
                Ok(UNAuthorizationStatus::Denied) => NotifierStatus::Unavailable {
                    reason: "notifications are disabled for Stead Notifier in System Settings"
                        .to_owned(),
                },
                Ok(
                    UNAuthorizationStatus::Authorized
                    | UNAuthorizationStatus::Provisional
                    | UNAuthorizationStatus::Ephemeral,
                ) => {
                    self.authorized.store(true, Ordering::SeqCst);
                    NotifierStatus::Ready
                }
                Ok(_) => NotifierStatus::Ready,
                Err(reason) => NotifierStatus::Unavailable { reason },
            }
        }

        fn post(&self, request: &PostRequest) -> Option<NotifierStatus> {
            if let Err(reason) = self.ensure_authorized() {
                return Some(NotifierStatus::Unavailable { reason });
            }

            let content = UNMutableNotificationContent::new();
            content.setTitle(&NSString::from_str(&request.title));
            content.setBody(&NSString::from_str(&request.body));
            content.setSound(Some(&UNNotificationSound::defaultSound()));
            let user_info = build_user_info(&request.user_info);
            // SAFETY: `user_info` holds only `NSString` keys and values, which are plist-safe.
            unsafe {
                content.setUserInfo(&user_info);
            }

            let identifier = NSString::from_str(&request.id);
            let un_request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &identifier,
                &content,
                None,
            );
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(Some(tx));
            let block = RcBlock::new(move |error: *mut NSError| {
                let result = if let Some(error) = NonNull::new(error) {
                    // SAFETY: non-null `NSError` is valid for the duration of the callback.
                    let description = unsafe { error.as_ref() }.localizedDescription().to_string();
                    Err(format!("cannot deliver macOS notification: {description}"))
                } else {
                    Ok(())
                };
                if let Ok(mut guard) = tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(result);
                }
            });
            center.addNotificationRequest_withCompletionHandler(&un_request, Some(&block));
            match rx.recv_timeout(CALLBACK_TIMEOUT) {
                Ok(Ok(())) => Some(NotifierStatus::Ready),
                Ok(Err(reason)) => Some(NotifierStatus::Unavailable { reason }),
                Err(_) => Some(NotifierStatus::Unavailable {
                    reason: "timed out delivering macOS notification".to_owned(),
                }),
            }
        }

        fn withdraw(&self, id: &str) {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let id = NSString::from_str(id);
            let ids = NSArray::from_slice(&[&*id]);
            center.removePendingNotificationRequestsWithIdentifiers(&ids);
            center.removeDeliveredNotificationsWithIdentifiers(&ids);
        }

        fn quit(&self) {
            terminate_app();
        }
    }

    struct UnbundledBackend {
        reason: String,
    }

    impl NotificationBackend for UnbundledBackend {
        fn status(&self) -> NotifierStatus {
            NotifierStatus::Unavailable {
                reason: self.reason.clone(),
            }
        }

        fn post(&self, _request: &PostRequest) -> Option<NotifierStatus> {
            Some(self.status())
        }

        fn withdraw(&self, _id: &str) {}

        fn quit(&self) {
            terminate_app();
        }
    }

    fn terminate_app() {
        let block = RcBlock::new(|| {
            if let Some(mtm) = MainThreadMarker::new() {
                NSApplication::sharedApplication(mtm).terminate(None);
            }
        });
        // SAFETY: `mainQueue` retains the block and runs it on the main thread.
        unsafe {
            NSOperationQueue::mainQueue().addOperationWithBlock(&block);
        }
    }

    fn build_user_info(entries: &BTreeMap<String, String>) -> Retained<NSDictionary> {
        let keys: Vec<Retained<NSString>> = entries.keys().map(|k| NSString::from_str(k)).collect();
        let values: Vec<Retained<NSString>> =
            entries.values().map(|v| NSString::from_str(v)).collect();
        let key_refs: Vec<&NSString> = keys.iter().map(Retained::as_ref).collect();
        let value_refs: Vec<&NSString> = values.iter().map(Retained::as_ref).collect();
        let typed = NSDictionary::<NSString, NSString>::from_slices(&key_refs, &value_refs);
        // SAFETY: Objective-C generics are type-erased, so `NSDictionary<NSString, NSString>` has
        // the identical runtime representation as `NSDictionary<AnyObject, AnyObject>`.
        unsafe { Retained::cast_unchecked::<NSDictionary>(typed) }
    }

    fn extract_user_info(dict: &NSDictionary) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for key in [
            USER_INFO_OBJECT,
            USER_INFO_NEEDS_YOU_ID,
            USER_INFO_SOCKET_PATH,
        ] {
            let ns_key = NSString::from_str(key);
            let key_obj: &AnyObject = ns_key.as_ref();
            if let Some(value) = dict.objectForKey(key_obj)
                && let Ok(string) = value.downcast::<NSString>()
            {
                out.insert(key.to_owned(), string.to_string());
            }
        }
        out
    }

    pub fn run(args: LaunchArgs) -> Result<(), String> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| "Stead Notifier must run on the main thread".to_owned())?;
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let config = RuntimeConfig::from_launch(args);
        let (clicks, inbox) = click_channel(config.click_ack_timeout);

        // `UNUserNotificationCenter.currentNotificationCenter` throws an ObjC exception when the
        // process has no bundle identifier (for example, if invoked outside Stead Notifier.app).
        let has_bundle_id = NSBundle::mainBundle().bundleIdentifier().is_some();
        let _delegate_guard: Option<Retained<SteadNotificationDelegate>>;
        let backend: Arc<dyn NotificationBackend> = if has_bundle_id {
            let delegate = SteadNotificationDelegate::new(clicks);
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let proto: &ProtocolObject<dyn UNUserNotificationCenterDelegate> =
                ProtocolObject::from_ref(&*delegate);
            center.setDelegate(Some(proto));
            // Keep a strong reference alive for the full lifetime of `app.run()`:
            // `UNUserNotificationCenter.delegate` is weak.
            _delegate_guard = Some(delegate);
            Arc::new(UserNotificationsBackend::new())
        } else {
            _delegate_guard = None;
            Arc::new(UnbundledBackend {
                reason: "Stead Notifier must be launched from Stead Notifier.app".to_owned(),
            })
        };

        let worker = thread::Builder::new()
            .name("stead-notifier-ipc".to_owned())
            .spawn(move || run_runtime(config, backend, inbox))
            .map_err(|error| format!("cannot start notifier IPC thread: {error}"))?;

        app.run();
        let _ = worker.join();
        Ok(())
    }
}
