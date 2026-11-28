# Native Rust code resolves these Kotlin members by exact JNI class and method names.
-keep class com.soufianodev.lingallery.native.mtp.NativeMtpBridge { *; }
-keep class com.soufianodev.lingallery.native.LinLogger { *; }
-keep class com.soufianodev.lingallery.native.MemoryManager { *; }

# sqlite-jdbc's native library references these Java classes by name.
-keep class org.sqlite.** { *; }
-keep interface org.sqlite.** { *; }

# Sketch discovers decoder and fetcher implementations through META-INF/services.
# Preserve service metadata and adapt provider names if the shrinker rewrites classes.
-keepresourcefiles META-INF/services/**
-adaptresourcefilecontents META-INF/services/**

# Keep the GIF provider reported in issue #9 and all Sketch provider implementations.
-keep class com.github.panpf.sketch.decode.internal.GifDecoderProvider { *; }
-keep class com.github.panpf.sketch.**Provider { *; }
-keep interface com.github.panpf.sketch.**Provider { *; }
