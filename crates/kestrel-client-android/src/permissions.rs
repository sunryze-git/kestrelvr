//! Runtime permissions, through JNI calls on the activity.
//!
//! `NativeActivity` does not override `onRequestPermissionsResult`, so the
//! client never hears the user's answer. It asks once at start-up and checks
//! `checkSelfPermission` again each time the activity resumes.

use android_activity::AndroidApp;
use anyhow::Context as _;
use jni::objects::{JObject, JObjectArray, JString};
use jni::refs::Global;
use jni::{Env, JavaVM, jni_sig, jni_str};

const RECORD_AUDIO: &str = "android.permission.RECORD_AUDIO";

/// `PackageManager.PERMISSION_GRANTED`.
const PERMISSION_GRANTED: i32 = 0;

/// The request code `requestPermissions` passes to
/// `onRequestPermissionsResult`, which `NativeActivity` ignores.
const REQUEST_CODE: i32 = 1;

/// Asks the user for the microphone unless the app already has it. Android
/// does not show the dialog again once the user has denied the permission
/// twice.
///
/// # Errors
///
/// Fails if the check fails. A failed request is logged on the main thread.
pub fn request_microphone(app: &AndroidApp) -> anyhow::Result<()> {
    if check(app, RECORD_AUDIO)? {
        tracing::info!("the microphone permission is granted");
        return Ok(());
    }
    tracing::info!("asking for the microphone permission");
    let main_thread_app = app.clone();
    // `Activity.requestPermissions` starts the system's permission activity,
    // which belongs on the activity's main thread.
    app.run_on_java_main_thread(Box::new(move || {
        if let Err(error) = with_activity(&main_thread_app, |env, activity| {
            request(env, activity, RECORD_AUDIO)
        })
        .context("cannot ask for the microphone permission")
        {
            tracing::warn!("{error:#}");
        }
    }));
    Ok(())
}

/// Whether the user has allowed the microphone. False, after a logged
/// warning, if the check fails.
pub fn microphone_granted(app: &AndroidApp) -> bool {
    check(app, RECORD_AUDIO).unwrap_or_else(|error| {
        tracing::warn!("{error:#}");
        false
    })
}

/// Whether the activity holds `permission`.
fn check(app: &AndroidApp, permission: &str) -> anyhow::Result<bool> {
    with_activity(app, |env, activity| {
        let permission = JString::new(env, permission)?;
        let status = env
            .call_method(
                activity,
                jni_str!("checkSelfPermission"),
                jni_sig!((permission: java.lang.String) -> jint),
                &[(&permission).into()],
            )?
            .i()?;
        Ok(status == PERMISSION_GRANTED)
    })
    .with_context(|| format!("cannot check the {permission} permission"))
}

/// Calls `Activity.requestPermissions` for one permission.
fn request(env: &mut Env<'_>, activity: &JObject<'_>, permission: &str) -> jni::errors::Result<()> {
    let permission = JString::new(env, permission)?;
    let permissions = JObjectArray::<JString>::new(env, 1, &permission)?;
    env.call_method(
        activity,
        jni_str!("requestPermissions"),
        jni_sig!((permissions: java.lang.String[], request_code: jint) -> void),
        &[(&permissions).into(), REQUEST_CODE.into()],
    )?
    .v()
}

/// Runs `call` with the activity on the current thread, attaching the thread
/// to the JVM if it is not attached. `attach_current_thread` gives `call` a
/// local reference frame of its own, and clears an exception that `call`
/// leaves pending and returns it as `Error::CaughtJavaException`.
fn with_activity<T>(
    app: &AndroidApp,
    call: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<T>,
) -> jni::errors::Result<T> {
    // `android-activity` sets the `jni` crate's `JavaVM` singleton before
    // `android_main` runs.
    let vm = JavaVM::singleton()?;
    vm.attach_current_thread(|env| {
        let activity = app.activity_as_ptr() as jni::sys::jobject;
        // SAFETY: `activity_as_ptr` returns a global reference to the
        // activity that `app` owns and keeps until it is dropped, which is
        // after this call. The `Cast` borrows it and does not delete it.
        let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&activity)? };
        call(env, &activity)
    })
}
