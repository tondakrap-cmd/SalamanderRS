package cz.k4.salamander

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PathsTest {
    @Test
    fun parentsOfLocalAndCloudPaths() {
        assertNull(parentOf("/"))
        assertEquals("/", parentOf("/storage"))
        assertEquals("/storage", parentOf("/storage/onedrive:"))
        assertNull(parentOf("onedrive://Můj účet"))
        assertEquals("onedrive://Můj účet", parentOf(join("onedrive://Můj účet", "složka")))
        assertEquals("gdrive://x/a", parentOf("gdrive://x/a/b"))
        assertEquals("x", nameOf("gdrive://x"))
    }

    @Test
    fun cloudPathsAreRecognized() {
        assertTrue(isCloud("gdrive://x") && isCloud("onedrive://x/a\nb"))
        assertFalse(isCloud("/storage/gdrive://x") || isCloud("sftp://x") || isCloud(""))
    }

    @Test
    fun accountsAreParsed() {
        assertTrue(CloudAccount.parse("").isEmpty())
        val accounts = CloudAccount.parse(List(2) { "gdrive://x\u0000gdrive\u0000x\u0000id\u0000secret\u0000\u0000me@example.com\u00001" }.joinToString("\u0000"))
        assertEquals(2, accounts.size)
        assertTrue(accounts[1].signedIn && accounts[1].isGoogle)
        assertEquals("Google Drive: x", accounts[1].label)
    }
}
