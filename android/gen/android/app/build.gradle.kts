import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

// Release signing: android/keystore/keystore.properties (created by tools/android-build.ps1
// -Release on first use; git-ignored). Without it release APKs are left unsigned.
val keystoreDir = rootProject.file("../../keystore")
val keystoreProperties = Properties().apply {
    val f = File(keystoreDir, "keystore.properties")
    if (f.exists()) f.inputStream().use { load(it) }
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

val ytDlpVersion = "2026.12.12"
val sideBySide = providers.environmentVariable("PLEX_OFFLINE_PREVIEW").orNull == "1"
val videoRuntime = tasks.register<VideoRuntimeTask>("prepareVideoRuntime") {
    version.set(ytDlpVersion)
    sha256.set("64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf")
    outputDir.set(layout.buildDirectory.dir("generated/videoRuntime/res"))
}
val upstreamFfmpeg = configurations.create("upstreamFfmpeg") {
    isCanBeConsumed = false
    isTransitive = false
}
val ffmpegRuntime = tasks.register<FfmpegRuntimeTask>("prepareFfmpegRuntime") {
    upstream.from(upstreamFfmpeg)
    ndkHome.set(providers.environmentVariable("NDK_HOME")
        .orElse(providers.environmentVariable("ANDROID_NDK_HOME")))
    outputAar.set(layout.buildDirectory.file("generated/videoRuntime/ffmpeg-0.18.1.aar"))
}

android {
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    // Use the same toolchain as the Rust build when stripping preview builds.
    if (sideBySide) {
        providers.environmentVariable("NDK_HOME").orElse(providers.environmentVariable("ANDROID_NDK_HOME"))
            .orNull?.let { path ->
                ndkPath = path
                val source = Properties()
                File(path, "source.properties").inputStream().use { source.load(it) }
                ndkVersion = source.getProperty("Pkg.Revision")
            }
    }
    namespace = "app.plexoffline"
    defaultConfig {
        buildConfigField("String", "YT_DLP_VERSION", "\"$ytDlpVersion\"")
        manifestPlaceholders["appLabel"] = "@string/app_name"
        manifestPlaceholders["activityLabel"] = "@string/main_activity_title"
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "app.plexoffline"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        minSdk = 26
        targetSdk = 36
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "1.0")
    }
    signingConfigs {
        if (keystoreProperties.getProperty("storeFile") != null) {
            create("release") {
                storeFile = File(keystoreDir, keystoreProperties.getProperty("storeFile"))
                storePassword = keystoreProperties.getProperty("storePassword")
                keyAlias = keystoreProperties.getProperty("keyAlias")
                keyPassword = keystoreProperties.getProperty("keyPassword")
            }
        }
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "false"
            isDebuggable = true
            isJniDebuggable = !sideBySide
            isMinifyEnabled = false
            packaging {
                if (sideBySide) {
                    // Keep the runtime archives intact. Omit the large Rust
                    // symbol tables from the installable preview.
                    jniLibs.keepDebugSymbols.add("**/*.zip.so")
                } else {
                    jniLibs.keepDebugSymbols.add("*/arm64-v8a/*.so")
                    jniLibs.keepDebugSymbols.add("*/armeabi-v7a/*.so")
                    jniLibs.keepDebugSymbols.add("*/x86/*.so")
                    jniLibs.keepDebugSymbols.add("*/x86_64/*.so")
                }
            }
        }
        getByName("release") {
            // Not debuggable: no WebView remote debugging, no run-as.
            isDebuggable = false
            isJniDebuggable = false
            signingConfigs.findByName("release")?.let { signingConfig = it }
            optimization {
               enable = true
            }
            proguardFiles(
                *fileTree(".") {
                  include("**/*.pro")
                  exclude("build/**")
                }.files.toTypedArray()
            )
        }
    }
    // Tauri rewrites applicationIdSuffix inside the debug block from its
    // project-wide config. Keep the opt-in, per-build override separate.
    if (sideBySide) buildTypes.named("debug") {
        applicationIdSuffix = ".preview"
        manifestPlaceholders["appLabel"] = "Plex Offline Preview"
        manifestPlaceholders["activityLabel"] = "Plex Offline Preview"
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    buildFeatures {
        buildConfig = true
    }
    // The Android wrapper starts its bundled executables from nativeLibraryDir.
    packaging.jniLibs.useLegacyPackaging = true
}

androidComponents.onVariants { variant ->
    variant.sources.res?.addGeneratedSourceDirectory(videoRuntime, VideoRuntimeTask::outputDir)
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_1_8
    }
}

rust {
    rootDirRel = "../../../"
}

// Media3 (ExoPlayer) for the built-in player (PlayerActivity.kt). Kept on the 1.9 line so it
// matches the prebuilt FFmpeg audio decoder below.
val media3Version = "1.9.4"
// Prebuilt Media3 FFmpeg audio decoder (Jellyfin's build of the official extension, GPL-3.0):
// AC-3, E-AC-3, DTS, TrueHD, ... which most phones can't decode themselves. Picked up by
// ExoPlayer automatically when present. Disable with -Pplexoffline.ffmpegAudio=false
// (or in gradle.properties) if the license doesn't fit your distribution.
val ffmpegAudio = (findProperty("plexoffline.ffmpegAudio") ?: "true").toString().toBoolean()

dependencies {
    implementation("org.mozilla.geckoview:geckoview:162.0.20261218144139") {
        // All Media3 components must match the native player's FFmpeg decoder.
        exclude(group = "androidx.media3")
    }
    implementation("androidx.media3:media3-exoplayer-hls:$media3Version")
    implementation("androidx.browser:browser:1.8.0")
    implementation("com.google.android.gms:play-services-auth:21.5.1")
    implementation("androidx.recyclerview:recyclerview:1.4.0")
    implementation("io.github.junkfood02.youtubedl-android:library:0.18.1")
    add(upstreamFfmpeg.name, "io.github.junkfood02.youtubedl-android:ffmpeg:0.18.1@aar")
    implementation(files(ffmpegRuntime.flatMap { it.outputAar }))
    implementation("androidx.work:work-runtime:2.10.5")
    implementation("androidx.media3:media3-exoplayer:$media3Version")
    implementation("androidx.media3:media3-ui:$media3Version")
    implementation("androidx.media3:media3-session:$media3Version")
    implementation("androidx.media3:media3-datasource:$media3Version")
    // Streams go through OkHttp so the Plex token can be dropped on cross-host redirects.
    implementation("androidx.media3:media3-datasource-okhttp:$media3Version")
    if (ffmpegAudio) {
        implementation("org.jellyfin.media3:media3-ffmpeg-decoder:1.9.0+1")
    }
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test:runner:1.6.2")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = file("tauri.build.gradle.kts"))
