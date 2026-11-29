package com.soufianodev.lingallery.native

import java.nio.file.Files
import java.nio.file.StandardCopyOption

object NativeLibLoader {
    @Volatile var isAvailable = false
        private set

    @Synchronized
    fun load(): Boolean {
        if (isAvailable) return true
        try {
            System.loadLibrary("lingallery_native")
            isAvailable = true
            LinLogger.i("NativeLibLoader", "Native library loaded: lingallery_native")
            return true
        } catch (error: LinkageError) {
            LinLogger.w("NativeLibLoader", "System lookup failed; trying bundled native library: ${error.message}")
        } catch (error: Exception) {
            LinLogger.w("NativeLibLoader", "System lookup failed; trying bundled native library: ${error.message}")
        }
        return try {
            System.load(extractBundledLibrary())
            isAvailable = true
            LinLogger.i("NativeLibLoader", "Native library loaded from application bundle")
            true
        } catch (error: LinkageError) {
            isAvailable = false
            LinLogger.e("NativeLibLoader", "Bundled native library is missing, damaged, or incompatible; continuing without native-only features: ${error.message}", error)
            false
        } catch (error: Exception) {
            isAvailable = false
            LinLogger.e("NativeLibLoader", "Could not restore bundled native library; continuing without native-only features: ${error.message}", error)
            false
        }
    }

    private fun extractBundledLibrary(): String {
        val name = "liblingallery_native.so"
        val input = NativeLibLoader::class.java.getResourceAsStream("/native/$name")
            ?: throw IllegalStateException("Bundled native resource /native/$name is missing")
        val dir = Files.createTempDirectory("lingallery-native-")
        val partial = dir.resolve("$name.tmp")
        val target = dir.resolve(name)
        input.use { stream -> Files.newOutputStream(partial).use { output -> stream.copyTo(output) } }
        val validElf = Files.newInputStream(partial).use { stream ->
            val header = ByteArray(4)
            var offset = 0
            while (offset < header.size) {
                val count = stream.read(header, offset, header.size - offset)
                if (count < 0) break
                offset += count
            }
            offset == 4 && header[0] == 0x7f.toByte() && header[1] == 'E'.code.toByte() &&
                header[2] == 'L'.code.toByte() && header[3] == 'F'.code.toByte()
        }
        if (!validElf) throw IllegalStateException("Bundled native library is not a valid ELF file")
        try { Files.move(partial, target, StandardCopyOption.ATOMIC_MOVE) }
        catch (_: java.nio.file.AtomicMoveNotSupportedException) { Files.move(partial, target, StandardCopyOption.REPLACE_EXISTING) }
        dir.toFile().deleteOnExit()
        target.toFile().deleteOnExit()
        return target.toAbsolutePath().toString()
    }
}