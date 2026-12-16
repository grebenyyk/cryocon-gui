//! Keeping the app running while it talks to the instrument (macOS).
//!
//! When all of an app's windows are hidden or covered, macOS may put it
//! into "App Nap": the timers that drive its interface stop firing, while
//! its other threads keep running. For this app that meant the device
//! worker went on sampling into a queue that nobody drained — no log rows,
//! no chart — until the window came back, and the whole backlog then
//! landed at once (2026-12-08: forty minutes of readings under a single
//! timestamp). Holding a "user-initiated activity" is macOS's own way for
//! an app to say that it is doing something the user asked for and must
//! not be throttled.

/// Holds the "do not throttle this app" assertion for as long as it lives.
pub struct Awake {
    _activity: imp::Activity,
}

impl Awake {
    /// Ask the system not to throttle the app until the returned value is
    /// dropped. A no-op on platforms that have no such notion.
    pub fn acquire(reason: &str) -> Self {
        Self {
            _activity: imp::Activity::begin(reason),
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

    pub struct Activity(Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>);

    impl Activity {
        pub fn begin(reason: &str) -> Self {
            let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                // no App Nap — but the Mac may still go to sleep when it is
                // idle. Whether it does is the user's energy setting, not
                // this app's call to override.
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                &NSString::from_str(reason),
            );
            Self(Some(activity))
        }
    }

    impl Drop for Activity {
        fn drop(&mut self) {
            if let Some(activity) = &self.0 {
                // SAFETY: the token is the very one `beginActivityWithOptions`
                // handed us, and it is ended here exactly once.
                unsafe { NSProcessInfo::processInfo().endActivity(activity) };
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    /// Nothing to hold on other platforms.
    pub struct Activity;

    impl Activity {
        pub fn begin(_reason: &str) -> Self {
            Activity
        }
    }
}
