# Add project specific ProGuard rules here.
# You can control the set of applied configuration files using the
# proguardFiles setting in build.gradle.
#
# For more details, see
#   http://developer.android.com/guide/developing/tools/proguard.html

# If your project uses WebView with JS, uncomment the following
# and specify the fully qualified class name to the JavaScript interface
# class:
#-keepclassmembers class fqcn.of.javascript.interface.for.webview {
#   public *;
#}

# Uncomment this to preserve the line number information for
# debugging stack traces.
#-keepattributes SourceFile,LineNumberTable

# If you keep the line number information, uncomment this to
# hide the original source file name.
#-renamesourcefileattribute SourceFile

# Rust (android/src/bridge.rs) calls NativeBridge's static methods by name through JNI and
# implements its `native*` functions: R8 must not rename or drop any of them.
-keep class app.plexoffline.NativeBridge { *; }

# The wrapper maps its optional metadata model through Jackson.
-keep class com.yausername.youtubedl_android.mapper.** { *; }

# Commons Compress registers ZIP extra fields via Class.newInstance() when
# the video runtime extracts Python and FFmpeg on first use. R8 otherwise
# removes the empty constructors and ExtraFieldUtils cannot initialize.
-keep class org.apache.commons.compress.archivers.zip.** implements org.apache.commons.compress.archivers.zip.ZipExtraField {
    public <init>();
}

# Room 2.6 creates WorkManager's generated database by reflection. Its bundled
# rule keeps the class name but R8 can still drop its no-arg constructor and
# then optimize away the entire worker execution path, including res/raw/ytdlp.
-keep class androidx.work.impl.WorkDatabase_Impl {
    public <init>();
}
