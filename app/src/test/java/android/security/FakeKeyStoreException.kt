package android.security

/** In this package because the constructor of KeyStoreException is package-private. */
class FakeKeyStoreException(private val code: Int) : KeyStoreException() {
    override fun getNumericErrorCode(): Int = code
}
