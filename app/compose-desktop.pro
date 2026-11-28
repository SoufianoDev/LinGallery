# Native Rust code resolves these Kotlin members by exact JNI class and method names.
-keep class com.soufianodev.lingallery.native.mtp.NativeMtpBridge { *; }
-keep class com.soufianodev.lingallery.native.LinLogger { *; }
-keep class com.soufianodev.lingallery.native.MemoryManager { *; }

# sqlite-jdbc's native library references these Java classes by name.
-keep class org.sqlite.** { *; }
-keep interface org.sqlite.** { *; }

# ProGuard copies resource files by default. Adapt class names inside Sketch's
# ServiceLoader descriptors if any provider class is renamed during shrinking.
-adaptresourcefilecontents META-INF/services/**

# Keep the GIF provider reported in issue #9 and all Sketch provider implementations.
-keep class com.github.panpf.sketch.decode.internal.GifDecoderProvider { *; }
-keep class com.github.panpf.sketch.**Provider { *; }
-keep interface com.github.panpf.sketch.**Provider { *; }
