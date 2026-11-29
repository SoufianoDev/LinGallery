package com.soufianodev.lingallery.gallery.data

import com.soufianodev.lingallery.gallery.GalleryRepository
import com.soufianodev.lingallery.gallery.GalleryUiState
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files

class GalleryIndexTest {

    @Test
    fun recreatesMissingCacheDirectoryAndInitializesSqliteDriver() {
        val directory = Files.createTempDirectory("lingallery-gallery-index-test")
        val database = directory.resolve("removed-cache").resolve("index.db")
        val index = GalleryIndex(database)

        try {
            assertNull(index.loadSnapshot())
            assertTrue("SQLite database file should be created", Files.isRegularFile(database))
        } finally {
            index.close()
            Files.deleteIfExists(database)
            Files.deleteIfExists(database.parent)
            Files.deleteIfExists(directory)
        }
    }

    @Test
    fun discardsCorruptCacheAndCreatesANewDatabase() {
        val directory = Files.createTempDirectory("lingallery-gallery-index-corrupt-test")
        val database = directory.resolve("index.db")
        Files.writeString(database, "this is not a SQLite database")
        val index = GalleryIndex(database)

        try {
            assertNull(index.loadSnapshot())
            index.saveState(GalleryUiState())
            assertTrue("A fresh SQLite database should replace the corrupt cache", Files.size(database) > 0)
            val reopened = GalleryIndex(database)
            try {
                assertNull(reopened.loadSnapshot())
            } finally {
                reopened.close()
            }
        } finally {
            index.close()
            Files.deleteIfExists(database.resolveSibling("index.db-wal"))
            Files.deleteIfExists(database.resolveSibling("index.db-shm"))
            Files.deleteIfExists(database)
            Files.deleteIfExists(directory)
        }
    }

    @Test
    fun repairsAnExistingDatabaseWithMissingRequiredColumns() {
        val directory = Files.createTempDirectory("lingallery-gallery-index-schema-test")
        val database = directory.resolve("index.db")
        Class.forName("org.sqlite.JDBC")
        java.sql.DriverManager.getConnection("jdbc:sqlite:$database").use { connection ->
            connection.createStatement().use { statement ->
                statement.executeUpdate("CREATE TABLE albums (path TEXT PRIMARY KEY)")
                statement.executeUpdate("CREATE TABLE images (path TEXT PRIMARY KEY)")
            }
        }
        val index = GalleryIndex(database)
        try {
            assertNull(index.loadSnapshot())
            index.saveState(GalleryUiState())
            assertNull(index.loadSnapshot())
        } finally {
            index.close()
            Files.deleteIfExists(database.resolveSibling("index.db-wal"))
            Files.deleteIfExists(database.resolveSibling("index.db-shm"))
            Files.deleteIfExists(database)
            Files.deleteIfExists(directory)
        }
    }
    @Test
    fun unavailableCacheDoesNotPreventGalleryStartupOrSaving() {
        val directory = Files.createTempDirectory("lingallery-gallery-index-unavailable-test")
        val blockingFile = directory.resolve("not-a-directory")
        Files.writeString(blockingFile, "block cache directory creation")
        val database = blockingFile.resolve("index.db")
        val repository = GalleryRepository(
            scope = CoroutineScope(Dispatchers.Unconfined),
            galleryIndex = GalleryIndex(database),
        )

        try {
            assertNull(repository.loadCachedState())
            repository.saveState(GalleryUiState())
        } finally {
            repository.close()
            Files.deleteIfExists(blockingFile)
            Files.deleteIfExists(directory)
        }
    }
}
