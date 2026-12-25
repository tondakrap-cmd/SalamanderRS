package cz.k4.salamander

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TabletTest {
    @Test
    fun onlyTabletsGetTheTableOnTheirOwn() {
        assertTrue(Look().isTable(1280, 800))
        assertFalse("a phone on its side", Look().isTable(890, 411))
        assertTrue(Look(wanted = true).isTable(890, 411))
        assertFalse(Look(wanted = false).isTable(1280, 800))
        assertFalse("a narrow window", Look(wanted = true).isTable(400, 800))
    }

    @Test
    fun narrowPanelsDropTheLastColumns() {
        val all = mapOf(Column.SIZE to 60, Column.DATE to 110, Column.EXTENSION to 50, Column.PERMISSIONS to 80)
        assertEquals(all, fitting(all, 500, 170))
        assertEquals(listOf(Column.SIZE, Column.DATE), fitting(all, 350, 170).keys.toList())
        assertEquals(emptyMap<Column, Int>(), fitting(all, 200, 170))
        // A narrower column does not jump over a wider one that is more important.
        assertEquals(listOf(Column.SIZE), fitting(all, 300, 170).keys.toList())
    }

    @Test
    fun mapsAreReusedOnlyInsideTheirDirectory() {
        assertEquals("", relativeTo("/a/b", "/a/b"))
        assertEquals("c/d", relativeTo("/a/b", "/a/b/c/d"))
        assertEquals("a", relativeTo("/", "/a"))
        assertNull(relativeTo("/a/b", "/a/bc"))
        assertNull(relativeTo("/a/b", "/a"))
        assertEquals("x", relativeTo("sftp://nas", "sftp://nas/x"))
    }
}
