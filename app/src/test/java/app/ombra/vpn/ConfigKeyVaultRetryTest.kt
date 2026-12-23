package app.ombra.vpn

import android.security.FakeKeyStoreException
import android.security.KeyStoreException
import org.junit.After
import org.junit.Before
import org.junit.Rule
import org.junit.rules.TemporaryFolder
import java.io.InputStream
import java.io.OutputStream
import java.security.Key
import java.security.KeyStoreSpi
import java.security.Provider
import java.security.Security
import java.security.UnrecoverableKeyException
import java.security.cert.Certificate
import java.util.Collections
import java.util.Date
import java.util.Enumeration
import javax.crypto.spec.SecretKeySpec
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** What ConfigKeyVault does when the Keystore fails. The real Keystore is in the androidTest ConfigKeyVaultTest. */
class ConfigKeyVaultRetryTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private val keystore = FakeKeystore()
    private val provider = object : Provider("FakeAndroidKeyStore", 1.0, "test") {
        init {
            putService(object : Service(this, "KeyStore", "AndroidKeyStore", FakeKeystore::class.java.name, null, null) {
                override fun newInstance(constructorParameter: Any?): Any = keystore
            })
        }
    }
    private val waits = mutableListOf<Long>()
    private val vault by lazy { ConfigKeyVault(tmp.root, waits::add) }

    @Before
    fun addProvider() {
        Security.addProvider(provider)
    }

    @After
    fun removeProvider() {
        Security.removeProvider(provider.name)
    }

    @Test
    fun anErrorThatPassesKeepsTheStoredKey() {
        val key = assertNotNull(vault.loadOrCreate())
        val file = onDisk()

        keystore.fail(times = 5, SYSTEM_ERROR)
        assertContentEquals(key, vault.loadOrCreate())
        assertContentEquals(file, onDisk())
        assertEquals(listOf(200L, 400L, 800L, 1600L, 3200L), waits)
    }

    @Test
    fun anErrorThatStaysThrowsAndKeepsTheFile() {
        assertNotNull(vault.loadOrCreate())
        val file = onDisk()

        keystore.fail(times = Int.MAX_VALUE, SYSTEM_ERROR)
        assertFailsWith<IllegalStateException> { vault.loadOrCreate() }
        assertContentEquals(file, onDisk())
        assertTrue(waits.sum() in 20_000L..30_000L, "waited ${waits.sum()} ms")
    }

    @Test
    fun onlyALostKeyIsGone() {
        assertNotNull(vault.loadOrCreate())

        keystore.fail(times = 1, SYSTEM_ERROR)
        assertTrue(vault.read() is KeystoreVault.Read.Failed)
        // A KeyMint error can come after an OS update and pass: it must not delete the login.
        keystore.fail(times = 1, UnrecoverableKeyException().apply { initCause(FakeKeyStoreException(KeyStoreException.ERROR_KEYMINT_FAILURE)) })
        assertTrue(vault.read() is KeystoreVault.Read.Failed)
        keystore.fail(times = 1, IllegalStateException("no Keystore service"))
        assertTrue(vault.read() is KeystoreVault.Read.Failed)

        keystore.fail(times = 1, UnrecoverableKeyException().apply { initCause(FakeKeyStoreException(KeyStoreException.ERROR_KEY_CORRUPTED)) })
        assertTrue(vault.read() is KeystoreVault.Read.Gone)
        // An invalidated key: Android drops the cause.
        keystore.fail(times = 1, UnrecoverableKeyException("invalidated"))
        assertTrue(vault.read() is KeystoreVault.Read.Gone)
        keystore.key = null
        assertTrue(vault.read() is KeystoreVault.Read.Gone)
    }

    @Test
    fun aNewKeyIsStoredAfterAShortError() {
        keystore.fail(times = 2, SYSTEM_ERROR)
        val key = assertNotNull(vault.loadOrCreate())
        assertContentEquals(key, vault.loadOrCreate())
        assertEquals(listOf(200L, 400L), waits)
    }

    @Test
    fun aNewKeyThatCannotBeStoredGivesNull() {
        keystore.fail(times = Int.MAX_VALUE, SYSTEM_ERROR)
        assertNull(vault.loadOrCreate())
        assertEquals(listOf(200L, 400L), waits)
    }

    private fun onDisk() = tmp.root.listFiles().orEmpty().single().readBytes()

    private companion object {
        val SYSTEM_ERROR = UnrecoverableKeyException().apply {
            initCause(FakeKeyStoreException(KeyStoreException.ERROR_INTERNAL_SYSTEM_ERROR))
        }
    }

    /** Fails like AndroidKeyStoreSpi: getKey() throws, but containsAlias() hides the error and gives false. */
    private class FakeKeystore : KeyStoreSpi() {
        var key: Key? = SecretKeySpec(ByteArray(32) { it.toByte() }, "AES")
        private var failures = 0
        private var error: Exception? = null

        fun fail(times: Int, error: Exception) {
            failures = times
            this.error = error
        }

        private fun nextError(): Exception? = if (failures > 0) error.also { failures-- } else null

        override fun engineGetKey(alias: String, password: CharArray?): Key? {
            nextError()?.let { throw it }
            return key
        }

        override fun engineContainsAlias(alias: String): Boolean = nextError() == null && key != null
        override fun engineIsKeyEntry(alias: String): Boolean = engineContainsAlias(alias)
        override fun engineLoad(stream: InputStream?, password: CharArray?) = Unit

        override fun engineGetCertificateChain(alias: String): Array<Certificate>? = null
        override fun engineGetCertificate(alias: String): Certificate? = null
        override fun engineGetCreationDate(alias: String): Date? = null
        override fun engineSetKeyEntry(alias: String, key: Key, password: CharArray?, chain: Array<Certificate>?) = Unit
        override fun engineSetKeyEntry(alias: String, key: ByteArray, chain: Array<Certificate>?) = Unit
        override fun engineSetCertificateEntry(alias: String, cert: Certificate) = Unit
        override fun engineDeleteEntry(alias: String) = Unit
        override fun engineAliases(): Enumeration<String> = Collections.emptyEnumeration()
        override fun engineSize(): Int = 0
        override fun engineIsCertificateEntry(alias: String): Boolean = false
        override fun engineGetCertificateAlias(cert: Certificate): String? = null
        override fun engineStore(stream: OutputStream?, password: CharArray?) = Unit
    }
}
