package com.soufianodev.lingallery.gallery.data

import com.soufianodev.lingallery.gallery.GalleryUiState
import com.soufianodev.lingallery.model.Album
import com.soufianodev.lingallery.model.ImageFile
import com.soufianodev.lingallery.native.LinLogger
import java.nio.file.Files
import java.nio.file.Path
import java.sql.Connection
import java.sql.DriverManager
import java.sql.SQLException

class GalleryIndex(private val dbPath: Path = defaultDbPath()) {

    private var connection: Connection? = null

    private fun conn(): Connection {
        val current = connection
        if (current != null && !current.isClosed) return current
        return try {
            openConnection()
        } catch (error: SQLException) {
            if (!isDatabaseCorruption(error)) throw error
            discardCorruptDatabase(error)
            LinLogger.w("GalleryIndex", "Damaged gallery cache quarantined; creating a clean database")
            openConnection()
        }
    }

    private fun openConnection(): Connection {
        dbPath.toAbsolutePath().parent?.let { Files.createDirectories(it) }
        try {
            Class.forName("org.sqlite.JDBC", true, GalleryIndex::class.java.classLoader)
        } catch (e: ClassNotFoundException) {
            throw SQLException("SQLite JDBC driver is missing from the application runtime classpath", e)
        }
        val newConnection = DriverManager.getConnection("jdbc:sqlite:${dbPath.toAbsolutePath()}")
        try {
            migrate(newConnection)
            validateDatabase(newConnection)
        } catch (error: Exception) {
            try { newConnection.close() } catch (_: Exception) {}
            throw error
        }
        connection = newConnection
        return newConnection
    }

    private fun migrate(c: Connection) {
        c.createStatement().use { it.executeUpdate("""CREATE TABLE IF NOT EXISTS albums (path TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', scanned_at INTEGER NOT NULL DEFAULT 0, sort_order INTEGER NOT NULL DEFAULT 0)""") }
        c.createStatement().use { it.executeUpdate("""CREATE TABLE IF NOT EXISTS images (path TEXT PRIMARY KEY, album_path TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', extension TEXT NOT NULL DEFAULT '', size INTEGER NOT NULL DEFAULT 0, last_modified INTEGER NOT NULL DEFAULT 0)""") }
        c.createStatement().use { it.executeUpdate("""CREATE TABLE IF NOT EXISTS metadata (image_path TEXT PRIMARY KEY, exif_json TEXT, cached_at INTEGER NOT NULL DEFAULT 0)""") }
        c.createStatement().use { it.executeUpdate("""CREATE TABLE IF NOT EXISTS index_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '')""") }
        // CREATE TABLE IF NOT EXISTS cannot repair an incomplete table from an interrupted migration.
        ensureColumn(c, "albums", "path", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "albums", "name", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "albums", "scanned_at", "INTEGER NOT NULL DEFAULT 0")
        ensureColumn(c, "albums", "sort_order", "INTEGER NOT NULL DEFAULT 0")
        ensureColumn(c, "images", "path", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "images", "album_path", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "images", "name", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "images", "extension", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "images", "size", "INTEGER NOT NULL DEFAULT 0")
        ensureColumn(c, "images", "last_modified", "INTEGER NOT NULL DEFAULT 0")
        ensureColumn(c, "metadata", "image_path", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "metadata", "exif_json", "TEXT")
        ensureColumn(c, "metadata", "cached_at", "INTEGER NOT NULL DEFAULT 0")
        ensureColumn(c, "index_meta", "key", "TEXT NOT NULL DEFAULT ''")
        ensureColumn(c, "index_meta", "value", "TEXT NOT NULL DEFAULT ''")
    }

    private fun ensureColumn(c: Connection, table: String, column: String, declaration: String) {
        val exists = c.createStatement().use { statement ->
            statement.executeQuery("PRAGMA table_info($table)").use { rows ->
                var found = false
                while (rows.next()) if (rows.getString("name") == column) found = true
                found
            }
        }
        if (!exists) c.createStatement().use { it.executeUpdate("ALTER TABLE $table ADD COLUMN $column $declaration") }
    }

    private fun validateDatabase(c: Connection) {
        val result = c.createStatement().use { statement ->
            statement.executeQuery("PRAGMA quick_check(1)").use { rows -> if (rows.next()) rows.getString(1) else "no result" }
        }
        if (!result.equals("ok", ignoreCase = true)) throw SQLException("SQLite integrity check failed: $result", null, 11)
    }
    fun loadSnapshot(): GalleryUiState? = try {
        loadSnapshotFromConnection(conn())
    } catch (error: SQLException) {
        if (!isDatabaseCorruption(error)) throw error
        discardCorruptDatabase(error)
        null
    }

    private fun loadSnapshotFromConnection(c: Connection): GalleryUiState? {
        val albumRows = c.createStatement().executeQuery(
            "SELECT path, name FROM albums ORDER BY sort_order ASC"
        )
        val albums = mutableListOf<Album>()
        while (albumRows.next()) {
            val albumPath = albumRows.getString("path")
            val name = albumRows.getString("name")
            val imgStmt = c.prepareStatement(
                "SELECT path, name, extension, size, last_modified FROM images WHERE album_path = ? ORDER BY last_modified DESC"
            )
            imgStmt.setString(1, albumPath)
            val imgRows = imgStmt.executeQuery()
            val images = mutableListOf<ImageFile>()
            while (imgRows.next()) {
                images.add(
                    ImageFile(
                        path = Path.of(imgRows.getString("path")),
                        name = imgRows.getString("name"),
                        extension = imgRows.getString("extension"),
                        size = imgRows.getLong("size"),
                        lastModified = imgRows.getLong("last_modified")
                    )
                )
            }
            imgRows.close()
            imgStmt.close()
            if (images.isNotEmpty()) {
                albums.add(
                    Album(
                        path = Path.of(albumPath),
                        name = name,
                        images = images,
                        previewPath = images.first().path
                    )
                )
            }
        }
        albumRows.close()
        if (albums.isEmpty()) return null
        val validated = albums.mapNotNull { album ->
            val valid = album.images.filter { Files.exists(it.path) }
            if (valid.isEmpty()) null else album.copy(images = valid, previewPath = valid.first().path)
        }
        if (validated.isEmpty()) return null
        return GalleryUiState(
            albums = validated,
            isScanning = false
        ).sortAlbums()
    }

    fun saveState(state: GalleryUiState) {
        val c = conn()
        c.autoCommit = false
        try {
            c.createStatement().executeUpdate("DELETE FROM images")
            c.createStatement().executeUpdate("DELETE FROM albums")
            val albumStmt = c.prepareStatement(
                "INSERT OR REPLACE INTO albums (path, name, scanned_at, sort_order) VALUES (?, ?, ?, ?)"
            )
            val imageStmt = c.prepareStatement(
                "INSERT OR REPLACE INTO images (path, album_path, name, extension, size, last_modified) VALUES (?, ?, ?, ?, ?, ?)"
            )
            val now = System.currentTimeMillis()
            for ((index, album) in state.albums.filter { !it.isDeviceAlbum }.withIndex()) {
                albumStmt.setString(1, album.path.toString())
                albumStmt.setString(2, album.name)
                albumStmt.setLong(3, now)
                albumStmt.setInt(4, index)
                albumStmt.executeUpdate()
                for (image in album.images) {
                    imageStmt.setString(1, image.path.toString())
                    imageStmt.setString(2, album.path.toString())
                    imageStmt.setString(3, image.name)
                    imageStmt.setString(4, image.extension)
                    imageStmt.setLong(5, image.size)
                    imageStmt.setLong(6, image.lastModified)
                    imageStmt.executeUpdate()
                }
            }
            albumStmt.close()
            imageStmt.close()
            c.commit()
        } catch (e: Exception) {
            try { c.rollback() } catch (_: Exception) {}
            if (e is SQLException && isDatabaseCorruption(e)) {
                discardCorruptDatabase(e)
                saveState(state)
                return
            }
            throw e
        } finally {
            try { if (!c.isClosed) c.autoCommit = true } catch (_: Exception) {}
        }
    }

    fun saveAlbum(album: Album) {
        val c = conn()
        val maxStmt = c.createStatement()
        val maxRows = maxStmt.executeQuery("SELECT COALESCE(MAX(sort_order), -1) + 1 AS next_order FROM albums")
        val nextOrder = if (maxRows.next()) maxRows.getInt("next_order") else 0
        maxRows.close()
        maxStmt.close()

        val stmt = c.prepareStatement(
            "INSERT OR REPLACE INTO albums (path, name, scanned_at, sort_order) VALUES (?, ?, ?, ?)"
        )
        stmt.setString(1, album.path.toString())
        stmt.setString(2, album.name)
        stmt.setLong(3, System.currentTimeMillis())
        stmt.setInt(4, nextOrder)
        stmt.executeUpdate()
        stmt.close()
    }

    fun removeAlbum(albumPath: Path) {
        val c = conn()
        val delImages = c.prepareStatement("DELETE FROM images WHERE album_path = ?")
        delImages.setString(1, albumPath.toString())
        delImages.executeUpdate()
        delImages.close()
        val delAlbum = c.prepareStatement("DELETE FROM albums WHERE path = ?")
        delAlbum.setString(1, albumPath.toString())
        delAlbum.executeUpdate()
        delAlbum.close()
    }

    fun saveImage(albumPath: Path, image: ImageFile) {
        val c = conn()
        val stmt = c.prepareStatement(
            "INSERT OR REPLACE INTO images (path, album_path, name, extension, size, last_modified) VALUES (?, ?, ?, ?, ?, ?)"
        )
        stmt.setString(1, image.path.toString())
        stmt.setString(2, albumPath.toString())
        stmt.setString(3, image.name)
        stmt.setString(4, image.extension)
        stmt.setLong(5, image.size)
        stmt.setLong(6, image.lastModified)
        stmt.executeUpdate()
        stmt.close()
    }

    fun removeImage(albumPath: Path, imagePath: Path) {
        val c = conn()
        val stmt = c.prepareStatement("DELETE FROM images WHERE path = ?")
        stmt.setString(1, imagePath.toString())
        stmt.executeUpdate()
        stmt.close()
    }

    fun saveMetadata(imagePath: Path, exifJson: String) {
        val c = conn()
        val stmt = c.prepareStatement(
            "INSERT OR REPLACE INTO metadata (image_path, exif_json, cached_at) VALUES (?, ?, ?)"
        )
        stmt.setString(1, imagePath.toString())
        stmt.setString(2, exifJson)
        stmt.setLong(3, System.currentTimeMillis())
        stmt.executeUpdate()
        stmt.close()
    }

    fun loadMetadata(imagePath: Path): String? {
        val c = conn()
        val stmt = c.prepareStatement(
            "SELECT exif_json FROM metadata WHERE image_path = ?"
        )
        stmt.setString(1, imagePath.toString())
        val rows = stmt.executeQuery()
        val result = if (rows.next()) rows.getString("exif_json") else null
        rows.close()
        stmt.close()
        return result
    }

    private fun isDatabaseCorruption(error: SQLException): Boolean {
        val pending = ArrayDeque<Throwable>()
        val visited = HashSet<Throwable>()
        pending.add(error)
        while (pending.isNotEmpty()) {
            val current = pending.removeFirst()
            if (!visited.add(current)) continue
            if (current is SQLException) {
                val code = current.errorCode and 0xFF
                val message = current.message.orEmpty().lowercase()
                if (code == 11 || code == 26 || "database disk image is malformed" in message ||
                    "file is not a database" in message || "malformed database schema" in message ||
                    "integrity check failed" in message) return true
                current.nextException?.let(pending::add)
            }
            current.cause?.let(pending::add)
        }
        return false
    }

    /** Preserve the damaged application cache for diagnostics before rebuilding it. */
    private fun discardCorruptDatabase(error: SQLException) {
        close()
        val parent = dbPath.toAbsolutePath().parent ?: throw SQLException("Cannot determine gallery cache directory", error)
        Files.createDirectories(parent)
        val suffix = ".corrupt-${System.currentTimeMillis()}"
        val files = listOf(dbPath, dbPath.resolveSibling(dbPath.fileName.toString() + "-wal"), dbPath.resolveSibling(dbPath.fileName.toString() + "-shm"))
        try {
            for (source in files) {
                if (!Files.exists(source)) continue
                val destination = source.resolveSibling(source.fileName.toString() + suffix)
                try { Files.move(source, destination, java.nio.file.StandardCopyOption.ATOMIC_MOVE) }
                catch (_: java.nio.file.AtomicMoveNotSupportedException) { Files.move(source, destination) }
            }
            LinLogger.w("GalleryIndex", "Quarantined corrupted cache at $dbPath; rebuilding from source files")
        } catch (moveError: Exception) {
            LinLogger.e("GalleryIndex", "Could not quarantine corrupted cache at $dbPath: ${moveError.message}", moveError)
            LinLogger.e("GalleryIndex", "Original SQLite corruption: ${error.message}")
            throw SQLException("Could not replace corrupted gallery cache at $dbPath", moveError)
        }
    }
    fun close() {
        try { connection?.close() } catch (_: Exception) {}
        connection = null
    }

    companion object {
        fun defaultDbPath(): Path {
            val home = Path.of(System.getProperty("user.home"))
            val xdgCache = System.getenv("XDG_CACHE_HOME")
                ?.let { runCatching { Path.of(it) }.getOrNull() }
                ?.takeIf { it.isAbsolute }
                ?: home.resolve(".cache")
            return xdgCache.resolve("lingallery").resolve("index.db")
        }
    }
}
