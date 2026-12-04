package io.github.sriharsha_y.pqc.android

import android.content.Context
import android.security.NetworkSecurityPolicy
import android.util.Log

/**
 * One-time Android-side initialization for `pqc_client`. Hands the
 * Application `Context` to the native side so TLS cert verification and
 * DNS resolution can reach the Android runtime.
 *
 * **Call exactly once, from `Application.onCreate`, BEFORE constructing
 * any [io.github.sriharsha_y.pqc.PqcHttpClient]**:
 *
 * ```kotlin
 * class MyApp : Application() {
 *   override fun onCreate() {
 *     super.onCreate()
 *     io.github.sriharsha_y.pqc.android.PqcAndroidInit.init(this)
 *   }
 * }
 * ```
 *
 * Skipping this throws on the first request:
 *   `io.github.sriharsha_y.pqc.InternalException: android context was not initialized`
 *
 * Idempotent. iOS has no equivalent: Apple's Security framework is process-wide.
 *
 * `init` also checks that certificate revocation lists can be downloaded
 * (see [isCrlFetchPermitted]) and logs a warning under the `PqcAndroidInit`
 * tag if they can't.
 */
object PqcAndroidInit {
    private const val TAG = "PqcAndroidInit"

    /**
     * CRL distribution host used to probe the app's cleartext policy. Google
     * Trust Services' CRL host: long-lived, CRL-only (no OCSP), and listed in
     * `@xml/pqc_network_security_config`, so any config that includes our
     * block permits it.
     */
    private const val PROBE_CRL_HOST = "c.pki.goog"

    @Volatile private var initialized = false

    init {
        // We may be called BEFORE any UniFFI surface is touched (which is
        // when UniFFI would otherwise loadLibrary), so force-load it here.
        System.loadLibrary("pqc_client")
    }

    /**
     * Hand the Android Context to rustls-platform-verifier. Pass the
     * Application context, NOT an Activity — the verifier holds the
     * reference for the lifetime of the process.
     */
    @JvmStatic
    fun init(context: Context) {
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            // applicationContext yields the long-lived reference even if a
            // caller hands us an Activity by mistake.
            nativeInit(context.applicationContext)
            initialized = true
        }
        warnIfCrlFetchBlocked()
    }

    /**
     * Whether this app's network security policy lets Android download
     * certificate revocation lists (CRLs), which CAs publish over plain
     * `http://`.
     *
     * When this is `false`, servers whose certificates carry only a CRL
     * distribution point (no OCSP responder) and staple no OCSP response fail
     * verification with `PqcError.TrustVerification` ("Revoked" in the
     * platform verifier). That covers current Let's Encrypt, Google Trust
     * Services and SSL.com certificates. Fix: reference
     * `@xml/pqc_network_security_config` from your `<application>`, or merge
     * its `<domain-config>` block into your own config. See docs/android.md.
     *
     * Probes one representative CRL host, so it answers "was the CRL
     * allowlist applied", not "is every CA's CRL host reachable".
     */
    @JvmStatic
    fun isCrlFetchPermitted(): Boolean =
        NetworkSecurityPolicy.getInstance().isCleartextTrafficPermitted(PROBE_CRL_HOST)

    private fun warnIfCrlFetchBlocked() {
        if (isCrlFetchPermitted()) return
        Log.w(
            TAG,
            "Cleartext to CRL hosts is blocked by this app's network security " +
                "policy, so certificates from CRL-only CAs (Let's Encrypt, Google " +
                "Trust Services, SSL.com, ...) will fail verification as revoked. " +
                "Add android:networkSecurityConfig=\"@xml/pqc_network_security_config\" " +
                "to <application>, or merge its <domain-config> block into your " +
                "existing config. See docs/android.md, section \"Certificate " +
                "revocation (CRL) on Android\".",
        )
    }

    /**
     * Resolves to `Java_io_github_sriharsha_1y_pqc_android_PqcAndroidInit_nativeInit`
     * in src/android_init.rs. The JVM derives the JNI symbol from the
     * fully-qualified class + method name; the `_` in `sriharsha_y` is
     * JNI-mangled to `_1`. Grep for `_nativeInit` when debugging
     * UnsatisfiedLinkError, not `_init`.
     */
    @JvmStatic
    private external fun nativeInit(context: Context)
}
