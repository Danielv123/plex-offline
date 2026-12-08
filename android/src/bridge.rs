//! JNI bridge to the Kotlin side (`app.plexoffline.NativeBridge`).
//!
//! Rust -> Kotlin: static methods on `NativeBridge`, called from any Rust thread through the
//! application context (no activity needed, so it keeps working while the UI is closed).
//! Kotlin -> Rust: `NativeBridge.native*` external functions exported below.
//!
//! On non-Android hosts (desktop `cargo check`) every call is a no-op.
use plex_offline_core::app::platform::{DownloadActivity, Notification, PowerStatus};
use plex_offline_core::app::App;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "android")]
pub use android::*;

/// Settings the Kotlin job scheduler needs (it caches them for boot-time scheduling).
pub fn background_config_json(s: &plex_offline_core::model::Settings) -> String {
    serde_json::json!({
        "wifi_only": s.wifi_only,
        "background_sync_hours": s.background_sync_hours,
        "background_charging_only": s.background_charging_only,
    })
    .to_string()
}

#[cfg(not(target_os = "android"))]
mod host {
    use super::*;
    pub fn external_files_dir() -> Option<PathBuf> {
        None
    }
    pub fn init(_app: Arc<App>) {}
    pub fn notify(_n: &Notification) -> bool {
        false
    }
    pub fn download_activity(_a: &DownloadActivity) {}
    pub fn open_url(url: &str) -> anyhow::Result<()> {
        anyhow::bail!("cannot open {url} on this host")
    }
    pub fn player_unavailable_reason() -> Option<String> {
        Some("The Android player is not available on this host".into())
    }
    pub fn player_play(_json: &str) -> anyhow::Result<()> {
        anyhow::bail!("The Android player is not available on this host")
    }
    pub fn player_command(_id: u64, _cmd: &str, _arg: i64) -> anyhow::Result<()> {
        anyhow::bail!("The Android player is not available on this host")
    }
    pub fn background_config_changed(_json: &str) {}
    pub fn power_status() -> Option<PowerStatus> {
        None
    }
    pub fn open_battery_settings() -> anyhow::Result<()> {
        anyhow::bail!("not available on this host")
    }
}
#[cfg(not(target_os = "android"))]
pub use host::*;

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use anyhow::{anyhow, Context, Result};
    use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
    use jni::sys::{jboolean, jint, jlong, jstring};
    use jni::{JNIEnv, JavaVM};
    use plex_offline_core::download::network::NetworkState;
    use plex_offline_core::player::native::NativePlayerEvent;
    use std::sync::mpsc::{channel, Sender};
    use std::sync::{Mutex, OnceLock};

    const BRIDGE_CLASS: &str = "app.plexoffline.NativeBridge";

    static VM: OnceLock<JavaVM> = OnceLock::new();
    /// Application context, when the core was started headless (no tao/ndk_context).
    static CTX: OnceLock<GlobalRef> = OnceLock::new();
    static CLASS: OnceLock<GlobalRef> = OnceLock::new();
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    static PLAYER_EVENTS: OnceLock<Mutex<Sender<(u64, String)>>> = OnceLock::new();

    fn vm() -> Result<&'static JavaVM> {
        if let Some(v) = VM.get() {
            return Ok(v);
        }
        let ctx = ndk_context::android_context();
        // SAFETY: ndk_context holds the process JavaVM pointer (set by tao on first onCreate).
        let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }?;
        Ok(VM.get_or_init(|| vm))
    }

    /// Application context: ours when started headless, else the one tao keeps.
    fn context<'a>() -> JObject<'a> {
        if let Some(g) = CTX.get() {
            // SAFETY: a global reference we never delete.
            return unsafe { JObject::from_raw(g.as_obj().as_raw()) };
        }
        // SAFETY: a global reference that is never deleted.
        unsafe { JObject::from_raw(ndk_context::android_context().context().cast()) }
    }

    fn clear_exception(env: &mut JNIEnv) {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
    }

    /// Run `f` with an attached env and the NativeBridge class.
    fn with_bridge<T>(f: impl FnOnce(&mut JNIEnv, &JClass) -> Result<T>) -> Result<T> {
        let vm = vm()?;
        let mut env = vm.attach_current_thread_permanently()?;
        let class = match CLASS.get() {
            Some(c) => c,
            None => {
                // FindClass on a native thread only sees system classes: use the app loader.
                let ctx = context();
                let loader = env
                    .call_method(&ctx, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
                    .l()?;
                let name = env.new_string(BRIDGE_CLASS)?;
                let cls = env
                    .call_method(
                        &loader,
                        "loadClass",
                        "(Ljava/lang/String;)Ljava/lang/Class;",
                        &[JValue::Object(&name)],
                    )
                    .inspect_err(|_| clear_exception(&mut env))?
                    .l()?;
                let g = env.new_global_ref(cls)?;
                CLASS.get_or_init(|| g)
            }
        };
        let cls: &JClass = <&JClass>::from(class.as_obj());
        let r = f(&mut env, cls);
        clear_exception(&mut env);
        r
    }

    fn get_string(env: &mut JNIEnv, o: JObject) -> Result<Option<String>> {
        if o.is_null() {
            return Ok(None);
        }
        let s: JString = o.into();
        let v: String = env.get_string(&s)?.into();
        Ok(Some(v))
    }

    pub fn external_files_dir() -> Option<PathBuf> {
        let r: Result<Option<String>> = (|| {
            let vm = vm()?;
            let mut env = vm.attach_current_thread_permanently()?;
            let ctx = context();
            let dir = env
                .call_method(
                    &ctx,
                    "getExternalFilesDir",
                    "(Ljava/lang/String;)Ljava/io/File;",
                    &[JValue::Object(&JObject::null())],
                )?
                .l()?;
            if dir.is_null() {
                return Ok(None);
            }
            let p = env
                .call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])?
                .l()?;
            let s = get_string(&mut env, p);
            clear_exception(&mut env);
            s
        })();
        match r {
            Ok(p) => p.map(PathBuf::from),
            Err(e) => {
                tracing::warn!("external files dir: {e:#}");
                None
            }
        }
    }

    /// Called once the core runs: remember it, start the player event worker, and let the
    /// Kotlin side register its callbacks (network, notification channels).
    pub fn init(app: Arc<App>) {
        let _ = APP.set(app.clone());
        let (tx, rx) = channel::<(u64, String)>();
        let _ = PLAYER_EVENTS.set(Mutex::new(tx));
        let worker_app = app.clone();
        let _ = std::thread::Builder::new()
            .name("player-events".into())
            .spawn(move || {
                // One ordered worker: an end-of-episode event may block while the next
                // episode is looked up.
                for (id, json) in rx {
                    match serde_json::from_str::<NativePlayerEvent>(&json) {
                        Ok(ev) => worker_app.player.native_event(id, ev),
                        Err(e) => tracing::warn!("bad player event {json}: {e}"),
                    }
                }
            });
        let r = with_bridge(|env, cls| {
            let ctx = context();
            env.call_static_method(
                cls,
                "init",
                "(Landroid/content/Context;)V",
                &[JValue::Object(&ctx)],
            )?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::error!("NativeBridge.init failed: {e:#}");
        }
    }

    pub fn notify(n: &Notification) -> bool {
        with_bridge(|env, cls| {
            let t = env.new_string(&n.title)?;
            let x = env.new_string(&n.text)?;
            Ok(env
                .call_static_method(
                    cls,
                    "notify",
                    "(Ljava/lang/String;Ljava/lang/String;Z)Z",
                    &[
                        JValue::Object(&t),
                        JValue::Object(&x),
                        JValue::Bool(n.warning as u8),
                    ],
                )?
                .z()?)
        })
        .unwrap_or_else(|e| {
            tracing::warn!("notify: {e:#}");
            false
        })
    }

    pub fn download_activity(a: &DownloadActivity) {
        let r = with_bridge(|env, cls| {
            let json = env.new_string(serde_json::to_string(a)?)?;
            env.call_static_method(
                cls,
                "onDownloadActivity",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&json)],
            )?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!("download activity: {e:#}");
        }
    }

    pub fn open_url(url: &str) -> Result<()> {
        let ok = with_bridge(|env, cls| {
            let u = env.new_string(url)?;
            Ok(env
                .call_static_method(cls, "openUrl", "(Ljava/lang/String;)Z", &[JValue::Object(&u)])?
                .z()?)
        })?;
        ok.then_some(()).ok_or_else(|| anyhow!("no app can open {url}"))
    }

    /// None if the Kotlin player can play, else why not.
    pub fn player_unavailable_reason() -> Option<String> {
        with_bridge(|env, cls| {
            let o = env
                .call_static_method(cls, "playerUnavailableReason", "()Ljava/lang/String;", &[])?
                .l()?;
            get_string(env, o)
        })
        .unwrap_or_else(|e| Some(format!("player bridge: {e:#}")))
    }

    /// Kotlin returns null on success or an error message.
    fn result_of(env: &mut JNIEnv, o: JObject) -> Result<()> {
        match get_string(env, o)? {
            None => Ok(()),
            Some(e) => Err(anyhow!("{e}")),
        }
    }

    pub fn player_play(json: &str) -> Result<()> {
        with_bridge(|env, cls| {
            let j = env.new_string(json)?;
            let o = env
                .call_static_method(
                    cls,
                    "playerPlay",
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[JValue::Object(&j)],
                )?
                .l()?;
            result_of(env, o)
        })
        .context("player")
    }

    pub fn player_command(id: u64, cmd: &str, arg: i64) -> Result<()> {
        with_bridge(|env, cls| {
            let c = env.new_string(cmd)?;
            let o = env
                .call_static_method(
                    cls,
                    "playerCommand",
                    "(JLjava/lang/String;J)Ljava/lang/String;",
                    &[JValue::Long(id as i64), JValue::Object(&c), JValue::Long(arg)],
                )?
                .l()?;
            result_of(env, o)
        })
    }

    /// Settings that shape the background jobs changed (JSON, see `background_config`).
    pub fn background_config_changed(json: &str) {
        let r = with_bridge(|env, cls| {
            let j = env.new_string(json)?;
            env.call_static_method(
                cls,
                "onBackgroundConfig",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&j)],
            )?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!("background config: {e:#}");
        }
    }

    pub fn power_status() -> Option<PowerStatus> {
        let r = with_bridge(|env, cls| {
            let o = env
                .call_static_method(cls, "powerStatus", "()Ljava/lang/String;", &[])?
                .l()?;
            get_string(env, o)
        });
        match r {
            Ok(Some(json)) => serde_json::from_str(&json)
                .inspect_err(|e| tracing::warn!("power status {json}: {e}"))
                .ok(),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("power status: {e:#}");
                None
            }
        }
    }

    pub fn open_battery_settings() -> Result<()> {
        with_bridge(|env, cls| {
            let o = env
                .call_static_method(cls, "openBatterySettings", "()Ljava/lang/String;", &[])?
                .l()?;
            result_of(env, o)
        })
    }

    // ------------------------------------------------------------ Kotlin -> Rust

    /// `NativeBridge.nativeBackgroundConfig()`: JSON of `background_config` ("" before start).
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeBackgroundConfig(
        env: JNIEnv,
        _class: JClass,
    ) -> jstring {
        let json = APP.get().map(|a| background_config_json(&a.settings())).unwrap_or_default();
        env.new_string(json)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// `NativeBridge.nativeSetDownloadsAllowed(allowed)`: Kotlin's background policy (app
    /// visible, foreground job/service, or a background window running). Disallowing waits
    /// (up to ~8 s) until running transfers saved their progress: call it off the main thread.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeSetDownloadsAllowed(
        _env: JNIEnv,
        _class: JClass,
        allowed: jboolean,
    ) {
        let (Some(app), Some(rt)) = (APP.get(), crate::core::runtime()) else { return };
        let app = app.clone();
        rt.block_on(plex_offline_core::app::set_downloads_allowed(
            &app,
            allowed != 0,
            std::time::Duration::from_secs(8),
        ));
    }

    /// `NativeBridge.nativeSyncNow(timeoutMs)`: run a sync pass and wait for it.
    /// 1 = ok, 0 = failed, -1 = timed out / core not running. Blocks: not on the main thread.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeSyncNow(
        _env: JNIEnv,
        _class: JClass,
        timeout_ms: jlong,
    ) -> jint {
        let (Some(app), Some(rt)) = (APP.get(), crate::core::runtime()) else { return -1 };
        let app = app.clone();
        let t = std::time::Duration::from_millis(timeout_ms.max(0) as u64);
        match rt.block_on(plex_offline_core::app::sync_now(&app, t)) {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        }
    }

    /// `NativeBridge.nativeOnNetwork(connected, metered)`: default network changed.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeOnNetwork(
        _env: JNIEnv,
        _class: JClass,
        connected: jboolean,
        metered: jboolean,
    ) {
        let Some(app) = APP.get() else { return };
        let net = NetworkState {
            known: true,
            connected: connected != 0,
            metered: metered != 0,
        };
        let app = app.clone();
        // Off the Android callback thread (settings read, db access).
        if let Some(rt) = crate::core::runtime() {
            rt.spawn(async move { plex_offline_core::app::network_changed(&app, net) });
        }
    }

    /// `NativeBridge.nativeStartHeadless(appContext, dataDir, cacheDir, externalFilesDir)`:
    /// start the core without an activity (download job/service restarted by Android).
    /// Idempotent. Returns true when the core runs.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeStartHeadless(
        mut env: JNIEnv,
        _class: JClass,
        ctx: JObject,
        data: JString,
        cache: JString,
        external: JString,
    ) -> jboolean {
        let r: Result<()> = (|| {
            if VM.get().is_none() {
                let vm = env.get_java_vm()?;
                let _ = VM.set(vm);
            }
            if CTX.get().is_none() {
                let g = env.new_global_ref(&ctx)?;
                let _ = CTX.set(g);
            }
            let s = |env: &mut JNIEnv, j: &JString| -> Result<String> {
                Ok(env.get_string(j)?.into())
            };
            let data = s(&mut env, &data)?;
            let cache = s(&mut env, &cache)?;
            let external = s(&mut env, &external)?;
            crate::core::start_with(crate::core::Dirs {
                data: data.into(),
                cache: cache.into(),
                external: (!external.is_empty()).then(|| external.into()),
            })?;
            Ok(())
        })();
        match r {
            Ok(()) => 1,
            Err(e) => {
                tracing::error!("headless start failed: {e:#}");
                0
            }
        }
    }

    /// `NativeBridge.nativeKick()`: the app became visible / the background job started:
    /// retry downloads and sync now instead of waiting for backoffs.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeKick(
        _env: JNIEnv,
        _class: JClass,
    ) {
        let Some(app) = APP.get() else { return };
        app.downloads.retry_now();
        app.sync.trigger();
        app.subs.kick();
    }

    /// `NativeBridge.nativeIsCoreRunning()`: lets services started by the system (job
    /// rescheduled after the process died) tell whether downloads can actually run.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeIsCoreRunning(
        _env: JNIEnv,
        _class: JClass,
    ) -> jboolean {
        APP.get().is_some() as jboolean
    }

    /// `NativeBridge.nativeOnPlayerEvent(sessionId, json)`: see `player::native`.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeOnPlayerEvent(
        mut env: JNIEnv,
        _class: JClass,
        session_id: jlong,
        json: JString,
    ) {
        let Ok(json) = env.get_string(&json).map(String::from) else {
            return;
        };
        if let Some(tx) = PLAYER_EVENTS.get() {
            let _ = tx.lock().unwrap().send((session_id as u64, json));
        }
    }
}
