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
}
