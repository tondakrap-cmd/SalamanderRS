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
    fun remotePathsAreRecognized() {
        assertTrue(isServer("sftp://me@host:22/a") && !isServer("gdrive://sftp://x") && !isServer("/sftp://x"))
        assertEquals("sftp://me@host:22", parentOf("sftp://me@host:22/a"))
        assertTrue(isServer("smb://NAS/a") && parentOf("smb://NAS") == null)
        assertTrue(isRemote("gdrive://x") && isRemote("onedrive://x/a\nb"))
        assertFalse(isRemote("/storage/gdrive://x") || isRemote("ftp://x") || isRemote(""))
    }

    @Test
    fun trashIsRecognized() {
        val trash = Trash.of("/storage/emulated/0")
        assertTrue(Trash.contains(trash) && Trash.contains("$trash/a/b"))
        assertEquals("/storage/emulated/0", Trash.storageOf("$trash/a"))
        assertFalse(Trash.contains("/storage/emulated/0") || Trash.contains("sftp://x$trash"))
    }

    @Test
    fun serversAreParsed() {
        assertTrue(RemoteServer.parse("").isEmpty())
        val fields = listOf("sftp://Domov", "1", "Domov", "nas", "22", "me", "key", "/k", "", "1", "0", "1", "sftp", "", "")
        val share = listOf("smb://NAS", "2", "NAS", "nas", "445", "", "auto", "", "", "0", "0", "0", "smb", "data", "DOMA")
        val (server, disk) = RemoteServer.parse((fields + share).joinToString("\u0000"))
        assertEquals("Server: Domov", server.label)
        assertEquals("Síťový disk: NAS", disk.label)
        assertTrue(disk.isShare && !server.isShare && disk.share == "data" && disk.domain == "DOMA")
        assertTrue(server.savePassword && !server.hasPassword && server.connected)
    }

    @Test
    fun accountsAreParsed() {
        assertTrue(CloudAccount.parse("").isEmpty())
        val accounts = CloudAccount.parse(List(2) { "gdrive://x\u0000gdrive\u0000x\u0000id\u0000secret\u0000\u0000me@example.com\u00001" }.joinToString("\u0000"))
        assertEquals(2, accounts.size)
        assertTrue(accounts[1].signedIn && accounts[1].isGoogle)
        assertEquals("Google Drive: x", accounts[1].label)
    }

    @Test
    fun historyGoesBackAndForward() {
        val history = History(4)
        listOf("/a", "/b", "/b", "/c").forEach(history::add)
        assertEquals(listOf("/b", "/a"), history.others)
        assertEquals("/b", history.step(-1))
        // It could not be opened, so nothing has moved.
        assertEquals("/b", history.step(-1))
        history.add("/b")
        assertEquals("/a", history.step(-1))
        assertEquals("/c", history.step(1))
        history.add("/c")
        assertNull(history.step(1))
        history.step(-1)
        history.add("/b")
        history.add("/d")
        assertNull(history.step(1))
        listOf("/e", "/f").forEach(history::add)
        assertEquals(listOf("/e", "/d", "/b"), history.others)
    }

    @Test
    fun permissionsAreNumbers() {
        assertEquals("754", octalOf("-rwxr-xr--"))
        assertEquals("755", octalOf("rwsr-xr-t"))
        assertEquals("644", octalOf("rwSr--r--"))
        assertNull(octalOf(""))
    }

    @Test
    fun linesOfTextAreFound() {
        val lines = FileText.linesOf("První\r\ndruhý\n\ntřetí první\n")
        assertEquals(listOf("První", "druhý", "", "třetí první"), lines)
        assertEquals(listOf(4000, 1), FileText.linesOf("x".repeat(4001)).map { it.length })
        assertEquals(3, FileText.find(lines, "PRVNÍ", 1, true))
        assertEquals(0, FileText.find(lines, "první", 2, false))
        assertEquals(-1, FileText.find(lines, "první", 9, true))
    }

    @Test
    fun unknownVersionIsNeverTakenForAnyVersion() {
        assertEquals("5 x", Editor.versionFrom("\u00005 x"))
        val unknown = Editor.versionFrom("server neodpovídá\u0000")
        assertTrue(unknown.isNotEmpty())
        assertEquals(unknown, Editor.versionFrom("\u0000"))
        assertEquals(unknown, Editor.versionFrom(""))
    }
}
