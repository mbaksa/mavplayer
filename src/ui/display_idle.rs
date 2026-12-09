//! Keeps the display awake for the lifetime of visible video playback.

use gpui::BackgroundExecutor;

#[derive(Default)]
pub(super) struct DisplayIdle {
    requested: bool,
    guard: Option<platform::Inhibitor>,
}

impl DisplayIdle {
    pub(super) fn update(&mut self, keep_awake: bool, executor: &BackgroundExecutor) {
        if keep_awake == self.requested {
            return;
        }
        if keep_awake {
            self.requested = true;
            match platform::Inhibitor::acquire(executor) {
                Ok(guard) => self.guard = Some(guard),
                Err(err) => log::debug!("Could not keep the display awake: {err}"),
            }
        } else {
            self.release();
        }
    }

    pub(super) fn release(&mut self) {
        self.guard = None;
        self.requested = false;
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::BackgroundExecutor;
    use crate::app_name::APP_DISPLAY_NAME;
    use futures::channel::oneshot;
    use std::{collections::HashMap, time::Duration};
    use zbus::zvariant::{OwnedObjectPath, Value};

    const REASON: &str = "Playing video";
    const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
    const GNOME: &str = "org.gnome.SessionManager";
    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const IDLE: u32 = 8;

    pub(super) struct Inhibitor {
        // Dropping the sender also handles a pause while Inhibit is in flight.
        _release: oneshot::Sender<()>,
    }

    impl Inhibitor {
        pub(super) fn acquire(executor: &BackgroundExecutor) -> anyhow::Result<Self> {
            let (release, mut released) = oneshot::channel();
            executor
                .spawn(async move {
                    if released.try_recv().is_err() {
                        return;
                    }
                    if let Err(err) = inhibit_until_released(released).await {
                        log::debug!("Display idle inhibition: {err}");
                    }
                })
                .detach();
            Ok(Self { _release: release })
        }
    }

    async fn inhibit_until_released(mut released: oneshot::Receiver<()>) -> zbus::Result<()> {
        // Use a dedicated connection so the desktop can clear this request
        // on disconnect even if the player exits before it can call UnInhibit.
        let connection = zbus::connection::Builder::session()?.method_timeout(Duration::from_secs(2)).build().await?;
        if released.try_recv().is_err() {
            return Ok(());
        }
        if std::env::var_os("FLATPAK_ID").is_none() {
            // Some desktops still export the older /ScreenSaver object path.
            for path in ["/org/freedesktop/ScreenSaver", "/ScreenSaver"] {
                if let Ok(reply) = connection
                    .call_method(Some(SCREENSAVER), path, Some(SCREENSAVER), "Inhibit", &(APP_DISPLAY_NAME, REASON))
                    .await
                {
                    let cookie: u32 = reply.body().deserialize()?;
                    let _ = released.await;
                    connection.call_method(Some(SCREENSAVER), path, Some(SCREENSAVER), "UnInhibit", &(cookie,)).await?;
                    return Ok(());
                }
                if released.try_recv().is_err() {
                    return Ok(());
                }
            }
            let path = "/org/gnome/SessionManager";
            if let Ok(reply) = connection
                .call_method(Some(GNOME), path, Some(GNOME), "Inhibit", &(APP_DISPLAY_NAME, 0u32, REASON, IDLE))
                .await
            {
                let cookie: u32 = reply.body().deserialize()?;
                let _ = released.await;
                connection.call_method(Some(GNOME), path, Some(GNOME), "Uninhibit", &(cookie,)).await?;
                return Ok(());
            }
            if released.try_recv().is_err() {
                return Ok(());
            }
        }

        let options = HashMap::from([("reason", Value::from(REASON))]);
        let request: OwnedObjectPath = connection
            .call_method(
                Some(PORTAL),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Inhibit"),
                "Inhibit",
                &("", IDLE, options),
            )
            .await?
            .body()
            .deserialize()?;
        let _ = released.await;
        connection
            .call_method(Some(PORTAL), request.as_str(), Some("org.freedesktop.portal.Request"), "Close", &())
            .await?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::BackgroundExecutor;
    use crate::app_name::APP_DISPLAY_NAME;
    use core_foundation::{
        base::TCFType,
        string::{CFString, CFStringRef},
    };

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, assertion: *mut u32) -> i32;
        fn IOPMAssertionRelease(assertion: u32) -> i32;
    }

    pub(super) struct Inhibitor(u32);

    impl Inhibitor {
        pub(super) fn acquire(_: &BackgroundExecutor) -> anyhow::Result<Self> {
            const ASSERTION_LEVEL_ON: u32 = 255;
            let kind = CFString::new("PreventUserIdleDisplaySleep");
            let name = CFString::new(&format!("{APP_DISPLAY_NAME} is playing video"));
            let mut assertion = 0;
            let result = unsafe {
                IOPMAssertionCreateWithName(
                    kind.as_concrete_TypeRef(),
                    ASSERTION_LEVEL_ON,
                    name.as_concrete_TypeRef(),
                    &mut assertion,
                )
            };
            anyhow::ensure!(result == 0, "IOPMAssertionCreateWithName returned {result:#x}");
            Ok(Self(assertion))
        }
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            unsafe { IOPMAssertionRelease(self.0) };
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::BackgroundExecutor;
    use std::{marker::PhantomData, rc::Rc};

    const ES_CONTINUOUS: u32 = 0x80000000;
    const ES_DISPLAY_REQUIRED: u32 = 0x00000002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    // The request belongs to the GPUI thread that set it.
    pub(super) struct Inhibitor(PhantomData<Rc<()>>);

    impl Inhibitor {
        pub(super) fn acquire(_: &BackgroundExecutor) -> anyhow::Result<Self> {
            let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
            anyhow::ensure!(previous != 0, "SetThreadExecutionState failed");
            Ok(Self(PhantomData))
        }
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}
