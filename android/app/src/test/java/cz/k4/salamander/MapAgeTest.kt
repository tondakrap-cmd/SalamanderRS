package cz.k4.salamander

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MapAgeTest {
    private val age = MapAge()

    @Test
    fun isReadAgainOnlyAfterLaterChanges() {
        age.begin(1_000)
        age.finish(1_500)
        assertNull(age.delay())
        // The panel was read just before the map.
        age.changed(1_000)
        assertNull(age.delay())
        age.changed(1_001)
        assertEquals(4_000L, age.delay())
        age.begin(6_000)
        age.finish(6_010)
        assertNull(age.delay())
    }

    @Test
    fun readingIsNeverInterrupted() {
        age.begin(1_000)
        age.changed(2_000)
        assertNull(age.delay())
        age.finish(500_000)
        assertEquals(60_000L, age.delay())
        // The map was only drawn again.
        age.finish(900_000)
        assertEquals(60_000L, age.delay())
    }

    @Test
    fun differentFilesAreRecognized() {
        fun entry(name: String, size: Long, modified: Long? = 5) = Entry("/a/$name", name, '-', size, modified)
        val old = listOf(entry("a", 1), entry("b", 2))
        assertTrue(hasSameFiles(old, listOf(entry("b", 2), entry("a", 1))))
        assertFalse(hasSameFiles(old, listOf(entry("a", 1), entry("b", 3))))
        assertFalse(hasSameFiles(old, listOf(entry("a", 1), entry("b", 2, 6))))
        assertFalse(hasSameFiles(old, listOf(entry("a", 1), entry("c", 2))))
        assertFalse(hasSameFiles(old, old + entry("c", 0)))
    }
}
