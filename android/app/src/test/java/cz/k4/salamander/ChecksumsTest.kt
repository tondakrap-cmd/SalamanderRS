package cz.k4.salamander

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ChecksumsTest {
    @Test
    fun sums() {
        val sums = Checksums.compute("abc".byteInputStream()) { true }!!
        assertEquals("900150983cd24fb0d6963f7d28e17f72", sums[0])
        assertEquals("a9993e364706816aba3e25717850c26c9cd0d89d", sums[1])
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", sums[2])
        assertNull(Checksums.compute("abc".byteInputStream()) { false })
    }

    @Test
    fun comparing() {
        val sums = listOf(32, 40, 64, 128).map { "ab".repeat(it / 2) }
        assertEquals("", Checksums.verdict(" ", sums))
        for (text in listOf(sums[2], sums[2].uppercase(), "${sums[2]} *file.iso\n", "SHA256 (file.iso) = ${sums[2]}", "sha256:${sums[2]}")) {
            assertEquals("Souhlasí (SHA-256).", Checksums.verdict(text, sums))
        }
        assertTrue(Checksums.verdict("0".repeat(40), sums).startsWith("Nesouhlasí! "))
        assertTrue(Checksums.verdict("hello", sums).startsWith("Tohle není"))
    }
}
