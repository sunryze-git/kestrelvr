//! The activity's lifecycle and input events. The `NativeActivity` glue in
//! `android-activity` holds the activity's lifecycle callbacks until
//! `android_main` polls for events (`set_activity_state` in
//! `native_activity/glue.rs`), so the frame loop polls them every frame.

use std::fmt;
use std::time::Duration;

use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};

use crate::permissions;

/// The activity was destroyed, and `android_main` should return.
#[derive(Debug)]
pub struct Destroyed;

impl fmt::Display for Destroyed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the activity was destroyed")
    }
}

impl std::error::Error for Destroyed {}

/// The app's activity, as `android_main` was given it.
#[derive(Debug)]
pub struct Activity<'a> {
    app: &'a AndroidApp,
}

impl<'a> Activity<'a> {
    pub fn new(app: &'a AndroidApp) -> Self {
        Self { app }
    }

    pub fn app(&self) -> &'a AndroidApp {
        self.app
    }

    /// Handles the events that arrive within `timeout`, and returns once
    /// one arrives or `timeout` passes.
    ///
    /// # Errors
    ///
    /// Fails once the activity is destroyed.
    pub fn poll(&self, timeout: Duration) -> Result<(), Destroyed> {
        let mut destroyed = false;
        let mut input = false;
        let mut resumed = false;
        self.app.poll_events(Some(timeout), |event| {
            let PollEvent::Main(event) = event else {
                return;
            };
            match event {
                MainEvent::Destroy => destroyed = true,
                MainEvent::InputAvailable => input = true,
                MainEvent::Start => tracing::info!("activity started"),
                MainEvent::Resume { .. } => {
                    tracing::info!("activity resumed");
                    resumed = true;
                }
                MainEvent::Pause => tracing::info!("activity paused"),
                MainEvent::Stop => tracing::info!("activity stopped"),
                _ => {}
            }
        });
        if resumed {
            tracing::info!(
                granted = permissions::microphone_granted(self.app),
                "microphone permission"
            );
        }
        if input {
            self.skip_input();
        }
        if destroyed {
            tracing::info!("activity destroyed");
            return Err(Destroyed);
        }
        Ok(())
    }

    /// Reads and returns the pending key and touch events unhandled, so the
    /// system does not wait for them. The controllers reach the client
    /// through OpenXR.
    fn skip_input(&self) {
        let Ok(mut events) = self.app.input_events_iter() else {
            return;
        };
        while events.next(|_| InputStatus::Unhandled) {}
    }
}
