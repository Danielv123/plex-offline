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
        "bandwidth_limit_kbps": s.bandwidth_limit_kbps,
        "min_free_space_mb": s.min_free_space_mb,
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
    pub fn init(_app: Arc<App>, _rt: tokio::runtime::Handle) {}
    pub fn notify(_n: &Notification) -> bool {
        false
    }
    pub fn download_activity(_a: &DownloadActivity) -> bool {
        true
    }
    pub fn open_url(url: &str) -> anyhow::Result<()> {
        anyhow::bail!("cannot open {url} on this host")
    }
    pub fn open_video_library() -> anyhow::Result<()> {
        anyhow::bail!("Video downloads are available on Android")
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
    pub fn regular_version() -> Option<String> {
        None
    }
    pub fn video_diagnostics() -> Option<String> {
        None
    }
    pub fn install_apk(_path: &std::path::Path, _separate: bool) -> anyhow::Result<()> {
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
    /// The core's runtime (set with APP, before the core's services start).
    static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();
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

    /// Run `f` on a thread attached to the VM inside its own JNI local frame: our threads stay
    /// attached permanently, so local references would otherwise pile up until the thread
    /// ends. Any pending Java exception is cleared on every path.
    fn with_env<T>(f: impl FnOnce(&mut JNIEnv) -> Result<T>) -> Result<T> {
        let vm = vm()?;
        let mut env = vm.attach_current_thread_permanently()?;
        let r = env.with_local_frame(16, |env| {
            let r = f(env);
            clear_exception(env);
            r
        });
        clear_exception(&mut env);
        r
    }

    /// Run `f` with an attached env (own local frame) and the NativeBridge class.
    fn with_bridge<T>(f: impl FnOnce(&mut JNIEnv, &JClass) -> Result<T>) -> Result<T> {
        with_env(|env| {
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
                        )?
                        .l()?;
                    let g = env.new_global_ref(cls)?;
                    CLASS.get_or_init(|| g)
                }
            };
            let cls: &JClass = <&JClass>::from(class.as_obj());
            f(env, cls)
        })
    }

    /// Never let a Rust panic unwind into the JVM (that aborts the process; in a headless
    /// start it would become a crash loop of the restarted service).
    fn guard<T>(what: &str, default: T, f: impl FnOnce() -> T) -> T {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(v) => v,
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                tracing::error!("panic in {what}: {msg}");
                default
            }
        }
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
        let r: Result<Option<String>> = with_env(|env| {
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
            get_string(env, p)
        });
        match r {
            Ok(p) => p.map(PathBuf::from),
            Err(e) => {
                tracing::warn!("external files dir: {e:#}");
                None
            }
        }
    }

    /// Called once the core is built, before its services start: remember it, start the
    /// player event worker, and let the Kotlin side register its callbacks (network,
    /// notification channels, background policy), so their first reports aren't lost.
    pub fn init(app: Arc<App>, rt: tokio::runtime::Handle) {
        let _ = RT.set(rt);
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

    /// True once Kotlin took it (false: not initialised yet; the monitor sends it again).
    pub fn download_activity(a: &DownloadActivity) -> bool {
        let r = with_bridge(|env, cls| {
            let json = env.new_string(serde_json::to_string(a)?)?;
            Ok(env
                .call_static_method(
                    cls,
                    "onDownloadActivity",
                    "(Ljava/lang/String;)Z",
                    &[JValue::Object(&json)],
                )?
                .z()?)
        });
        r.unwrap_or_else(|e| {
            tracing::warn!("download activity: {e:#}");
            false
        })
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

    pub fn open_video_library() -> Result<()> {
        let ok = with_bridge(|env, cls| {
            Ok(env.call_static_method(cls, "openVideoLibrary", "()Z", &[])?.z()?)
        })?;
        ok.then_some(()).ok_or_else(|| anyhow!("Cannot open the video library"))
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

    pub fn regular_version() -> Option<String> {
        with_bridge(|env, cls| {
            let o = env.call_static_method(cls, "regularVersion", "()Ljava/lang/String;", &[])?.l()?;
            get_string(env, o)
        }).ok().flatten()
    }

    pub fn video_diagnostics() -> Option<String> {
        with_bridge(|env, cls| {
            let o = env.call_static_method(cls, "videoDiagnostics", "()Ljava/lang/String;", &[])?.l()?;
            get_string(env, o)
        }).ok().flatten()
    }

    /// Open the system installer for a downloaded app update (`cache/updates/*.apk`).
    pub fn install_apk(path: &std::path::Path, separate: bool) -> Result<()> {
        let path = path.to_string_lossy().into_owned();
        with_bridge(|env, cls| {
            let p = env.new_string(&path)?;
            let o = env
                .call_static_method(
                    cls,
                    "installApk",
                    "(Ljava/lang/String;Z)Ljava/lang/String;",
                    &[JValue::Object(&p), JValue::Bool(separate.into())],
                )?
                .l()?;
            result_of(env, o)
        })
    }

    // ------------------------------------------------------------ Kotlin -> Rust

    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeVideoThumbnail(
        mut env: JNIEnv,
        _class: JClass,
        video: JString,
        persist: jboolean,
    ) -> jni::sys::jbyteArray {
        guard("nativeVideoThumbnail", std::ptr::null_mut(), || {
            let mut load = || -> Option<_> {
                let id: String = env.get_string(&video).ok()?.into();
                let image = plex_offline_core::youtube::thumb::load_card(APP.get()?, &id, persist != 0);
                let bytes = RT.get()?.block_on(image).ok()?;
                Some(env.byte_array_from_slice(&bytes).ok()?.into_raw())
            };
            load().unwrap_or(std::ptr::null_mut())
        })
    }

    /// The document picker supplies a file descriptor. Stream the export,
    /// without passing private history through a webview or a large JNI string.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeVideoHistory(
        _env: JNIEnv,
        _class: JClass,
        fd: jint,
    ) -> jint {
        use plex_offline_core::youtube::takeout::Activity;
        use std::os::fd::BorrowedFd;
        guard("nativeVideoHistory", -1, || {
            let read = || -> Result<usize> {
                let app = APP.get().context("Video library unavailable")?;
                anyhow::ensure!(fd >= 0, "No history document");
                // SAFETY: Kotlin holds its ParcelFileDescriptor open in use {}
                // for this synchronous call. Only our duplicate is closed here.
                let owned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
                Activity::read(std::fs::File::from(owned))?.import(&app.db)
            };
            read().map_or(-1, |count| count as jint)
        })
    }

    /// Native Android UI only. No URL handler or web API exposes these calls.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeVideo(
        mut env: JNIEnv,
        _class: JClass,
        request: JString,
        access: JString,
    ) -> jstring {
        use plex_offline_core::youtube::mobile::Library;
        static LIBRARY: OnceLock<Library> = OnceLock::new();
        guard("nativeVideo", std::ptr::null_mut(), || {
            let run = || -> Result<String> {
                let app = APP.get().context("Video library unavailable")?;
                let rt = RT.get().context("Video library unavailable")?;
                let input: String = env.get_string(&request)?.into();
                let grant = get_string(&mut env, access.into())?;
                if LIBRARY.get().is_none() {
                    let mut library = Library::new(app.db.clone())?;
                    library.feeds_changed = || {
                        let _ = with_bridge(|env, cls| {
                            env.call_static_method(cls, "onVideoFeedsChanged", "()V", &[])?;
                            Ok(())
                        });
                    };
                    let _ = LIBRARY.set(library);
                }
                let lib = LIBRARY.get().context("Video library unavailable")?;
                Ok(rt.block_on(lib.handle(&input, grant.as_deref())))
            };
            run().ok().and_then(|s| env.new_string(s).ok())
                .map_or(std::ptr::null_mut(), |s|s.into_raw())
        })
    }

    /// `NativeBridge.nativeBackgroundConfig()`: JSON of `background_config` ("" before start).
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeBackgroundConfig(
        env: JNIEnv,
        _class: JClass,
    ) -> jstring {
        guard("nativeBackgroundConfig", std::ptr::null_mut(), || {
            let json = APP.get().map(|a| background_config_json(&a.settings())).unwrap_or_default();
            env.new_string(json)
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut())
        })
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
        guard("nativeSetDownloadsAllowed", (), || {
            let (Some(app), Some(rt)) = (APP.get(), RT.get()) else { return };
            rt.block_on(plex_offline_core::app::set_downloads_allowed(
                app,
                allowed != 0,
                std::time::Duration::from_secs(8),
            ));
        })
    }

    /// `NativeBridge.nativeSyncNow(timeoutMs)`: run a sync pass and wait for it.
    /// 1 = ok, 0 = failed, -1 = timed out / core not running. Blocks: not on the main thread.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeSyncNow(
        _env: JNIEnv,
        _class: JClass,
        timeout_ms: jlong,
    ) -> jint {
        guard("nativeSyncNow", -1, || {
            let (Some(app), Some(rt)) = (APP.get(), RT.get()) else { return -1 };
            let t = std::time::Duration::from_millis(timeout_ms.max(0) as u64);
            match rt.block_on(plex_offline_core::app::sync_now(app, t)) {
                Some(true) => 1,
                Some(false) => 0,
                None => -1,
            }
        })
    }

    /// `NativeBridge.nativeOnNetwork(connected, metered)`: default network changed.
    /// Applied synchronously (cheap), so successive reports keep their order (Kotlin calls
    /// it from one thread at a time, see NetworkMonitor).
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeOnNetwork(
        _env: JNIEnv,
        _class: JClass,
        connected: jboolean,
        metered: jboolean,
    ) {
        guard("nativeOnNetwork", (), || {
            let (Some(app), Some(rt)) = (APP.get(), RT.get()) else { return };
            let net = NetworkState {
                known: true,
                connected: connected != 0,
                metered: metered != 0,
            };
            // Inside the runtime: the services it wakes may spawn tasks.
            let _rt = rt.enter();
            plex_offline_core::app::network_changed(app, net);
        })
    }

    /// `NativeBridge.nativeStartHeadless(appContext, dataDir, cacheDir, externalFilesDir)`:
    /// start the core without an activity (download job/service restarted by Android).
    /// Idempotent. Returns true when the core runs.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeStartHeadless(
        env: JNIEnv,
        _class: JClass,
        ctx: JObject,
        data: JString,
        cache: JString,
        external: JString,
    ) -> jboolean {
        guard("nativeStartHeadless", 0, move || start_headless(env, ctx, data, cache, external))
    }

    fn start_headless(
        mut env: JNIEnv,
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
        clear_exception(&mut env);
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
        guard("nativeKick", (), || {
            let (Some(app), Some(rt)) = (APP.get(), RT.get()) else { return };
            let _rt = rt.enter();
            app.downloads.retry_now();
            app.sync.trigger();
            app.subs.kick();
        })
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

    /// `NativeBridge.nativePlaybackInfo(sessionId)`: JSON of `download::PlaybackInfo` for the
    /// file the native session plays while it downloads; null when the session doesn't play
    /// a partial file (any more). Polled ~1/s by the player, off the main thread.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativePlaybackInfo(
        env: JNIEnv,
        _class: JClass,
        session_id: jlong,
    ) -> jstring {
        guard("nativePlaybackInfo", std::ptr::null_mut(), || {
            let Some(app) = APP.get() else { return std::ptr::null_mut() };
            let Some(info) = app.player.native_download_info(app, session_id as u64) else {
                return std::ptr::null_mut();
            };
            let Ok(json) = serde_json::to_string(&info) else { return std::ptr::null_mut() };
            env.new_string(json)
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut())
        })
    }

    /// `NativeBridge.nativeOnPlayerEvent(sessionId, json)`: see `player::native`.
    #[no_mangle]
    pub extern "system" fn Java_app_plexoffline_NativeBridge_nativeOnPlayerEvent(
        mut env: JNIEnv,
        _class: JClass,
        session_id: jlong,
        json: JString,
    ) {
        guard("nativeOnPlayerEvent", (), move || {
            let Ok(json) = env.get_string(&json).map(String::from) else {
                clear_exception(&mut env);
                return;
            };
            if let Some(tx) = PLAYER_EVENTS.get() {
                let _ = tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send((session_id as u64, json));
            }
        })
    }
}
