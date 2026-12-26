//! Keeps the computer from going to sleep on its own while something is
//! downloading. The screen may still turn off, and a sleep the user asks for
//! (the Start menu, closing the lid, "When queue finishes") still happens.

use std::future::Future;
use std::time::Duration;

/// How long the system may take to answer. On Linux a desktop service answers:
/// it may have to start first, and a stuck one can take minutes or never do.
const ANSWER_LIMIT: Duration = Duration::from_secs(30);

/// Holds the system's "stay awake" request, and drops it when told to or when
/// Apex exits.
#[derive(Default)]
pub struct KeepAwake {
    /// What was last asked for, whether or not the system agreed, so a refusal
    /// is logged once and tried again with the next download.
    wanted: bool,
    request: Option<request::Request>,
}

/// Stops waiting for a system that doesn't answer, so that the next download
/// can ask again.
async fn answer_within<T>(
    limit: Duration,
    answer: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(limit, answer)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {limit:?}")))
}

impl KeepAwake {
    /// Waits for the system's answer, up to `ANSWER_LIMIT`.
    pub async fn set(&mut self, wanted: bool) {
        if wanted == self.wanted {
            return;
        }
        self.wanted = wanted;
        if !wanted {
            self.request = None;
            crate::diag::log("keep-awake off");
            return;
        }
        match answer_within(ANSWER_LIMIT, request::Request::new()).await {
            Ok(r) => {
                self.request = Some(r);
                crate::diag::log("keep-awake on");
            }
            Err(e) => crate::diag::log(&format!("keep-awake failed error={e}")),
        }
    }

    #[cfg(test)]
    fn is_held(&self) -> bool {
        self.request.is_some()
    }
}

/// A Windows power request. It belongs to the process, unlike
/// `SetThreadExecutionState`, which ends with the thread that called it and so
/// can't be used from an async task. `powercfg /requests` lists it.
#[cfg(windows)]
mod request {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Power::{
        PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
    };
    use windows::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    pub struct Request(HANDLE);

    // SAFETY: a power request handle may be used and closed from any thread.
    unsafe impl Send for Request {}

    impl Request {
        pub async fn new() -> Result<Self, String> {
            let mut reason: Vec<u16> = "Apex is downloading\0".encode_utf16().collect();
            let context = REASON_CONTEXT {
                Version: 0, // POWER_REQUEST_CONTEXT_VERSION
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(reason.as_mut_ptr()),
                },
            };
            // SAFETY: `context` and the string it points at outlive the call,
            // which copies them. From here `Request` owns the handle.
            unsafe {
                let request = Request(PowerCreateRequest(&context).map_err(|e| e.to_string())?);
                PowerSetRequest(request.0, PowerRequestSystemRequired)
                    .map_err(|e| e.to_string())?;
                Ok(request)
            }
        }
    }

    impl Drop for Request {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and closed only here. Closing it also
            // clears the request.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// The desktop portal's "inhibit suspend", which GNOME, KDE and the others
/// answer in their own way. It lasts as long as the bus connection, so a crash
/// can't leave the computer awake.
#[cfg(target_os = "linux")]
mod request {
    use std::collections::HashMap;
    use zbus::zvariant::{OwnedObjectPath, Value};

    /// From the portal's documentation: 1 log out, 2 switch user, 4 suspend,
    /// 8 idle.
    const SUSPEND: u32 = 4;

    pub struct Request(#[allow(dead_code)] zbus::Connection);

    impl Request {
        pub async fn new() -> Result<Self, String> {
            let bus = zbus::Connection::session().await.map_err(|e| e.to_string())?;
            let options = HashMap::from([("reason", Value::from("Apex is downloading"))]);
            let reply = bus
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Inhibit"),
                    "Inhibit",
                    &("", SUSPEND, options),
                )
                .await
                .map_err(|e| e.to_string())?;
            reply
                .body()
                .deserialize::<OwnedObjectPath>()
                .map_err(|e| e.to_string())?;
            Ok(Request(bus))
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod request {
    pub struct Request;

    impl Request {
        pub async fn new() -> Result<Self, String> {
            Err("not supported on this system".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether anything on this PC is asking Windows to stay awake.
    #[cfg(windows)]
    fn system_required() -> bool {
        use windows::Win32::System::Power::{CallNtPowerInformation, SystemExecutionState};
        let mut state = 0u32;
        // SAFETY: the output buffer is a u32, the size this query returns.
        let status = unsafe {
            CallNtPowerInformation(
                SystemExecutionState,
                None,
                0,
                Some(&mut state as *mut u32 as *mut _),
                4,
            )
        };
        assert!(status.is_ok(), "{status:?}");
        state & 1 != 0 // ES_SYSTEM_REQUIRED
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_is_asked_to_stay_awake_only_while_wanted() {
        let mut k = KeepAwake::default();
        let before = system_required();
        k.set(false).await;
        assert!(!k.is_held());
        k.set(true).await;
        assert!(k.is_held());
        assert!(system_required());
        k.set(true).await;
        assert!(k.is_held());
        k.set(false).await;
        assert!(!k.is_held());
        // Another program may be holding a request of its own.
        println!("held before: {before}, after: {}", system_required());
        if !before {
            assert!(!system_required());
        }
    }

    #[tokio::test]
    async fn a_system_that_never_answers_is_given_up_on() {
        let never = std::future::pending::<Result<(), String>>();
        assert!(answer_within(Duration::from_millis(20), never).await.is_err());
        let prompt = answer_within(Duration::from_secs(5), async { Ok(7) });
        assert_eq!(prompt.await, Ok(7));
    }

    /// CI has no desktop portal: a refusal must be survivable.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_missing_portal_is_not_fatal() {
        let mut k = KeepAwake::default();
        k.set(true).await;
        k.set(false).await;
        assert!(!k.is_held());
    }
}
