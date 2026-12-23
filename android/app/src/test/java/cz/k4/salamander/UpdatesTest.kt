package cz.k4.salamander

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest

class UpdatesTest {
    @get:Rule
    val folder = TemporaryFolder()

    /** Several blocks of the download. */
    private val content = ByteArray(200_000) { (it * 7).toByte() }
    private val digest = MessageDigest.getInstance("SHA-256").digest(content).joinToString("") { "%02x".format(it) }
    private val target get() = File(folder.root, "salamander-rs-0.8.1.apk")

    private fun files() = folder.root.list().orEmpty().toList()

    private fun receive(input: InputStream, cancelled: () -> Boolean = { false }, progress: (Long) -> Unit = {}) =
        receive(input, target, content.size.toLong(), digest, cancelled) { done, _ -> progress(done) }

    @Test
    fun wholePackageIsKept() {
        assertTrue(receive(content.inputStream()) { assertFalse(target.exists()) })
        assertEquals(listOf(target.name), files())
        assertArrayEquals(content, target.readBytes())
    }

    @Test
    fun nothingIsLeftWhenCancelledAfterTheFirstBlock() {
        var received = 0L
        assertFalse(receive(content.inputStream(), { received > 0 }) { received = it })
        assertTrue(received in 1 until content.size)
        assertEquals(emptyList<String>(), files())
    }

    @Test
    fun cancelAfterTheLastBlockWins() {
        var received = 0L
        assertFalse(receive(content.inputStream(), { received == content.size.toLong() }) { received = it })
        assertEquals(emptyList<String>(), files())
    }

    @Test
    fun nothingIsLeftOfADamagedOrInterruptedPackage() {
        val damaged = content.copyOf().also { it[100_000]++ }
        val broken = object : InputStream() {
            private var blocks = 0
            override fun read() = throw IOException()
            override fun read(buffer: ByteArray) = if (blocks++ == 0) buffer.size else throw IOException("přerušeno")
        }
        for (input in listOf(damaged.inputStream(), content.inputStream(0, 1000), (content + 1).inputStream(), broken)) {
            assertThrows(IOException::class.java) { receive(input) }
            assertEquals(emptyList<String>(), files())
        }
    }

    @Test
    fun onlyTheKeyOfReleasesIsAccepted() {
        val resource = { name: String -> javaClass.getResourceAsStream("/$name")!!.readBytes() }
        val release = resource("release-certificate.der")
        assertTrue(isReleaseCertificate(listOf(release)))
        assertFalse(isReleaseCertificate(listOf(resource("debug-certificate.der"))))
        assertFalse(isReleaseCertificate(emptyList()))
        assertFalse(isReleaseCertificate(listOf(release, release)))
    }

    @Test
    fun versionsAreComparedAsNumbers() {
        val version = { text: String -> Version.parse(text)!! }
        assertTrue(version("0.10.0") > version("0.9.12"))
        assertTrue(version("1.0.0") > version("0.99.99"))
        assertFalse(version("0.8.0") > version("0.8.0"))
        for (text in listOf("", "1.2", "1.2.3.4", "0.8.0-rc1", "../../x")) assertNull(Version.parse(text))
    }
}
