package com.soufianodev.lingallery.gallery.data

import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files

class GalleryIndexTest {

    @Test
    fun initializesSqliteDatabaseWithExplicitlyLoadedDriver() {
        val directory = Files.createTempDirectory("lingallery-gallery-index-test")
        val database = directory.resolve("index.db")
        val index = GalleryIndex(database)

        try {
            assertNull(index.loadSnapshot())
            assertTrue("SQLite database file should be created", Files.isRegularFile(database))
        } finally {
            index.close()
            Files.deleteIfExists(database)
            Files.deleteIfExists(directory)
        }
    }
}
