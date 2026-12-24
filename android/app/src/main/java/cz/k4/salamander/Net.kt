package cz.k4.salamander

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.IOException
import java.net.ConnectException
import java.net.HttpURLConnection
import java.net.SocketTimeoutException
import java.net.URL
import java.net.UnknownHostException
import java.security.KeyStore
import java.util.concurrent.ConcurrentHashMap
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import kotlin.concurrent.thread

/** The HTTP client of the system for the core, which calls it from its threads (src/android.rs). */
object Net {
    /** Exchanges of the running job. */
    private val ofJob: MutableSet<Exchange> = ConcurrentHashMap.newKeySet()

    /** One request and its answer. */
    class Exchange(private val connection: HttpURLConnection) {
        private val stream by lazy { if (status < 400) connection.inputStream else connection.errorStream }
        val status: Int get() = explained { connection.responseCode }

        fun header(name: String): String? = connection.getHeaderField(name)

        private var received = 0L

        /** Returns -1 at the end. A part of the answer must not pass for all of it. */
        fun read(buffer: ByteArray): Int = explained {
            val length = stream?.read(buffer) ?: return@explained -1
            if (length >= 0) {
                received += length
            } else if (connection.contentLengthLong > received) {
                throw IOException("Spojení se přerušilo.")
            }
            length
        }

        fun close() {
            ofJob.remove(this)
            connection.disconnect()
        }

        internal fun send(body: ByteArray?) = explained {
            if (body != null) {
                connection.doOutput = true
                connection.setFixedLengthStreamingMode(body.size)
                connection.outputStream.use { it.write(body) }
            }
        }

        private fun <T> explained(action: () -> T): T = try {
            action()
        } catch (error: UnknownHostException) {
            throw IOException("Službu nelze najít. Zkontrolujte připojení k internetu.", error)
        } catch (error: ConnectException) {
            throw IOException("Ke službě se nelze připojit. Zkontrolujte připojení k internetu.", error)
        } catch (error: SocketTimeoutException) {
            throw IOException("Služba dlouho neodpovídá.", error)
        }
    }

    /** Sends a request; `headers` are names, each followed by its value. */
    @JvmStatic
    fun open(method: String, url: String, headers: Array<String>, body: ByteArray?, job: Boolean): Exchange {
        if (!url.startsWith("https://")) throw IOException("Nezabezpečené spojení není povolené.")
        val connection = URL(url).openConnection() as HttpURLConnection
        connection.requestMethod = method
        connection.connectTimeout = 20_000
        connection.readTimeout = 120_000
        // The core decides about redirects, because the token must not go elsewhere.
        connection.instanceFollowRedirects = false
        connection.useCaches = false
        connection.setRequestProperty("Accept-Encoding", "identity")
        for (at in headers.indices step 2) connection.setRequestProperty(headers[at], headers[at + 1])
        val exchange = Exchange(connection)
        if (job) ofJob.add(exchange)
        try {
            exchange.send(body)
        } catch (error: IOException) {
            exchange.close()
            throw error
        }
        return exchange
    }

    /** Ends the waiting of the cancelled job. Closing talks to the server, so not in the UI thread. */
    fun interruptJob() {
        val exchanges = ofJob.toList()
        if (exchanges.isNotEmpty()) thread(name = "interrupt") { exchanges.forEach { it.close() } }
    }
}

/** Protects the stored sign-ins with a key that never leaves the keystore of the system. */
object TokenKey {
    private const val ALIAS = "cloud-tokens"
    private const val NONCE = 12

    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    @JvmStatic
    @Synchronized
    fun seal(plain: ByteArray): ByteArray {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key())
        return cipher.iv + cipher.doFinal(plain)
    }

    @JvmStatic
    @Synchronized
    fun open(sealed: ByteArray): ByteArray {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, sealed, 0, NONCE))
        return cipher.doFinal(sealed, NONCE, sealed.size - NONCE)
    }
}
