package cz.k4.salamander

import java.io.InputStream
import java.security.MessageDigest

/** The same as src/checksum.rs. */
object Checksums {
    val KINDS = listOf("MD5", "SHA-1", "SHA-256", "SHA-512")

    /** Reads the stream once; `progress` gets the bytes read and returns false to stop. */
    fun compute(input: InputStream, progress: (Long) -> Boolean): List<String>? {
        val digests = KINDS.map(MessageDigest::getInstance)
        val buffer = ByteArray(1024 * 1024)
        var done = 0L
        while (true) {
            if (!progress(done)) return null
            val read = input.read(buffer)
            if (read < 0) break
            digests.forEach { it.update(buffer, 0, read) }
            done += read
        }
        return digests.map { digest -> digest.digest().joinToString("") { "%02x".format(it) } }
    }

    /** What to say about the sum the user wants to compare with; empty when there is none. */
    fun verdict(typed: String, sums: List<String>): String {
        if (typed.isBlank()) return ""
        // The sum stands at the beginning or at the end, a name may look like one too.
        val parts = typed.split(' ', '\t', '\n', '\r', '=', ':', '*').filter { it.isNotEmpty() }
        val known = { part: String -> sums.any { it.length == part.length } && part.all { it in '0'..'9' || it.lowercaseChar() in 'a'..'f' } }
        val wanted = listOfNotNull(parts.firstOrNull(), parts.lastOrNull()).firstOrNull(known)?.lowercase()
            ?: return "Tohle není součet MD5, SHA-1, SHA-256 ani SHA-512."
        val index = sums.indexOfFirst { it.length == wanted.length }
        return if (sums[index] == wanted) "Souhlasí (${KINDS[index]})." else "Nesouhlasí! Soubor má jiný součet ${KINDS[index]}."
    }
}
