# Android consumption guide

`pqc_client` on Android, consumed from:

- **A native Android app** using OkHttp / Retrofit / Ktor / raw `HttpURLConnection` (Sections 3 and 4)
- **A React Native Android app** (Section 5)
- **Direct from Kotlin/Java without any HTTP framework** (Section 6)

The Rust core, the `.so` files, and the generated Kotlin bindings are the same regardless of consumer.

> **Package note (upgraders):** the Kotlin bindings are published under
> `io.github.sriharsha_y.pqc` (matching the Maven group / AAR namespace).
> Earlier releases used UniFFI's default `uniffi.pqc`. If you are upgrading
> from such a release, update your imports (`uniffi.pqc.*` →
> `io.github.sriharsha_y.pqc.*`) and any proguard keep rule
> (`-keep class uniffi.pqc.** { *; }` → `io.github.sriharsha_y.pqc.**`).
> iOS/Swift consumers are unaffected (the binding is the `PqcCore` module).

## 1. Build outputs

> Regenerating bindings manually requires `--features cli` — the `uniffi-bindgen` binary is gated behind it so its deps (clap, goblin, uniffi_bindgen) stay out of the mobile archive.

After `make android` at the repo root:

```
target/jniLibs/                      # `--features cache` (the release-artifact default):
├── arm64-v8a/libpqc_client.so       # ~5.5 MiB  (modern devices)
├── armeabi-v7a/libpqc_client.so     # ~3.2 MiB  (old 32-bit ARM)
└── x86_64/libpqc_client.so          # ~6.7 MiB  (emulator; not shipped via Play)

generated/kotlin/
└── io/github/sriharsha_y/pqc/
    └── pqc.kt                       (UniFFI-generated Kotlin bindings)
```

The `.so` is dynamically linked, so the file size IS the on-device install
delta (the Play App Bundle ships only the device's ABI). With Play's default
on-the-wire compression the **download** size for arm64-v8a is ~2.6 MiB; the
**installed** footprint is ~5.5 MiB (the `.so` is stored uncompressed inside
the APK so `dlopen` can `mmap` it). Dropping the cache feature
(`PQC_CARGO_FEATURES=""` when building) saves ~0.8 MiB on arm64-v8a.

## 2. Packaging options

### A — Maven Central (recommended)

The library publishes to Maven Central on every release under the coordinates `io.github.sriharsha-y:pqc-mobile-client`. In the consumer's `build.gradle.kts`:

```kotlin
dependencies {
    implementation("io.github.sriharsha-y:pqc-mobile-client:0.14.0") // x-release-please-version
}
```

That pulls the AAR (with `arm64-v8a`, `armeabi-v7a`, `x86_64` slices), the Kotlin bindings, and the JNA + kotlinx-coroutines transitive dependencies in one declaration. No local cargo build, no manual `.so` vendoring.

> **If you use `PqcInterceptor`** (Section 3), declare OkHttp in your own dependencies — the AAR declares OkHttp as `compileOnly`, so it doesn't propagate transitively. Almost every Android consumer already has OkHttp (directly or via Retrofit / Ktor), but pure `HttpURLConnection` consumers who later add `PqcInterceptor` need to add:
> ```kotlin
> implementation("com.squareup.okhttp3:okhttp:4.9.0")  // or higher; 4.0+ supported
> ```

The published AAR is **self-contained**: it bundles the `rustls-platform-verifier` Kotlin glue (`org.rustls.platformverifier.*`) under its own `libs/` entry. Consumers do **not** need to add a separate Maven repository for it. Upstream serves those classes only from its own GitHub-hosted Maven archive. At build time, `scripts/sync-rustls-platform-verifier-android.sh` downloads the version matching `Cargo.lock` and verifies it against a SHA-256 pinned in this repo. It then extracts the classes jar, and AGP embeds it into our AAR. We take only the classes, not upstream's manifest, so our AAR never changes your app's network security config.

> **Required for most apps: allow CRL downloads.** Android checks certificate revocation by downloading CRLs over plain `http://`. Your app's default cleartext policy blocks that, so servers using Let's Encrypt, Google Trust Services or SSL.com certificates fail with `TrustVerification`. Add one manifest attribute, or merge one block into your existing config. See [Section 17](#17-certificate-revocation-crl-on-android).

### B — Tarball from the GitHub Release (no Maven access)

For consumers behind corporate proxies that block Maven Central, or for early integration before Maven Central publication is ready, download `pqc-mobile-client-X.Y.Z-android.tar.gz` from the release page and unpack:

- `jniLibs/*` → `app/src/main/jniLibs/`
- `kotlin/io/github/sriharsha_y/pqc/*.kt` → `app/src/main/java/io/github/sriharsha_y/pqc/` (the generated `pqc.kt` plus the hand-written `PqcConfigDefaults.kt` and `PqcInterceptor.kt`)
- `libs/rustls-platform-verifier-*.jar` → `app/libs/`  (vendored Kotlin glue; without it the first TLS handshake throws `NoClassDefFoundError: org.rustls.platformverifier.CertificateVerifier`)
- `res/xml/pqc_network_security_config.xml` → `app/src/main/res/xml/`  (the opt-in CRL allowlist; see [Section 17](#17-certificate-revocation-crl-on-android))

Add the JNA + coroutines deps to the consumer's `build.gradle` manually, plus `implementation(fileTree("libs") { include("*.jar") })` so AGP picks up the platform-verifier jar. If you use `PqcInterceptor`, add OkHttp too (see the note in Section 2A). Works but won't survive an Expo `prebuild`.

### C — Local Gradle module (development)

If you're hacking on `pqc-mobile-client` itself, build locally:

```bash
./scripts/build-android.sh
cd android && ./gradlew assembleRelease
```

The AAR lands at `android/build/outputs/aar/pqc-mobile-client-release.aar`. Reference it from the consumer with `implementation(files("path/to/pqc-mobile-client-release.aar"))` plus the JNA + coroutines deps. The wrapper pins Gradle 8.7 to match CI; the parent build's `preBuild` task fails with a helpful error if you forgot to run `scripts/build-android.sh` first (it extracts the rustls-platform-verifier jar into `android/libs/` that the AAR bundles).

## 3. Native Android — OkHttp / Retrofit / Ktor

OkHttp's `Interceptor` is the universal hook. The AAR ships an `open` base class `PqcInterceptor` whose defaults align with `OkHttpClient.Builder()` (10 s connect, 10 s read-idle, no total call timeout, no cache, 20-redirect cap) — with one deliberate divergence: cookies are managed by the Rust client (matching iOS), since OkHttp's own `cookieJar` is bypassed by the interceptor chain anyway. Subclass `PqcInterceptor` to customise the knobs you care about; the rest of the OkHttp pipeline — Retrofit, Ktor with the OkHttp engine, Apollo — inherits the swap unchanged.

```kotlin
import android.content.Context
import io.github.sriharsha_y.pqc.PqcConfig
import io.github.sriharsha_y.pqc.PqcInterceptor
import io.github.sriharsha_y.pqc.RedirectPolicy
import io.github.sriharsha_y.pqc.platformDefault

class AppPqcInterceptor(context: Context) : PqcInterceptor(context) {
    override fun makeConfig(context: Context): PqcConfig =
        PqcConfig.platformDefault(
            context = context,
            pinnedDomains = CertPins.pinnedDomains,      // see §10
            defaultTimeoutMs = 15_000UL,
            userAgent = "MyApp/1.0",                    // identify to bank WAF / Akamai
            redirectPolicy = RedirectPolicy.SameOriginOnly,
        )
}

// Install. Call prewarm() at app start to surface PqcHttpClient
// construction failures (bad pin, missing native library) here instead of
// on the first user request — wrap in try/catch to fall back to default
// OkHttp on failure if you want graceful degradation.
val pqc = AppPqcInterceptor(context).also { it.prewarm() }
val okHttp = OkHttpClient.Builder()
    .addInterceptor(authHeaderInterceptor)        // runs first
    .addInterceptor(observabilityInterceptor)
    .addInterceptor(pqc)                          // MUST be last — no chain.proceed()
    .build()

// Retrofit / Ktor / Apollo sit on top of okHttp unchanged.
val retrofit = Retrofit.Builder()
    .baseUrl("https://api.example.com/")
    .client(okHttp)
    .addConverterFactory(MoshiConverterFactory.create())
    .build()
```

That is the entire interceptor — no body-drain, no header conversion, no `parseProtocol`/`statusReasonPhrase` to maintain. The base class also:

- strips any inbound `Cookie:` header so the Rust client's jar is the only source of truth — OkHttp's `BridgeInterceptor` (the cookie-injection layer) runs *after* application interceptors and is bypassed when the chain short-circuits, so without this you'd get inconsistent cookie state across consumers.
- wraps `PqcException` in `IOException` so callers can catch the standard OkHttp error type.
- defaults to `enableCookies = true` (Rust client manages cookies — matches iOS and keeps session-based flows working through OkHttp interceptors) and `enableCache = false` (matches OkHttp's `cache = null`). Flip `enableCache` on in `makeConfig` to enable the Rust RFC 9111 cache; set `enableCookies = false` if you explicitly do not want any cookie state.

## 4. Native Android — `HttpURLConnection` or no framework

`HttpURLConnection` does not expose an interceptor model. The clean answer is to skip it and call `PqcHttpClient` directly (see Section 6). If the consumer code must keep `HttpURLConnection` semantics, wrap `PqcHttpClient` behind a thin `HttpURLConnection`-shaped facade — possible but ~150 LOC of glue, not provided here.

## 5. React Native Android

The RN networking module reads its `OkHttpClient` from `OkHttpClientProvider`. The factory **must** be installed before `super.onCreate()` to avoid [RN issue #34789](https://github.com/facebook/react-native/issues/34789) where a late swap silently no-ops.

```kotlin
// android/app/src/main/java/com/yourapp/MainApplication.kt
import com.facebook.react.modules.network.OkHttpClientProvider
import com.facebook.react.modules.network.OkHttpClientFactory
import com.facebook.react.modules.network.ReactCookieJarContainer
import io.github.sriharsha_y.pqc.android.PqcAndroidInit
import java.util.concurrent.TimeUnit

class MainApplication : Application(), ReactApplication {
    override fun onCreate() {
        // Install BEFORE super.onCreate(), or NetworkingModule may already
        // have built its client (react-native#34789 — silent no-op).
        PqcAndroidInit.init(this)
        val pqcInterceptor = AppPqcInterceptor(applicationContext)
        OkHttpClientProvider.setOkHttpClientFactory(OkHttpClientFactory {
            OkHttpClient.Builder()
                .connectTimeout(0, TimeUnit.MILLISECONDS)
                .readTimeout(0, TimeUnit.MILLISECONDS)
                .writeTimeout(0, TimeUnit.MILLISECONDS)
                .cookieJar(ReactCookieJarContainer())
                .addInterceptor(authHeaderInterceptor)
                .addInterceptor(observabilityInterceptor)
                .addInterceptor(pqcInterceptor)             // MUST be last
                .build()
        })
        super.onCreate()
        SoLoader.init(this, false)
        // ... rest of RN init
    }
}
```

The `AppPqcInterceptor` class is the subclass defined in Section 3.

Also apply the CRL network security config from [Section 17](#17-certificate-revocation-crl-on-android). That includes the **debug-only override**, which keeps Metro reachable: once any network security config is set, Android ignores the `usesCleartextTraffic="true"` that React Native's debug manifest relies on.

## 6. Direct use — no HTTP framework

For new code paths that don't have an existing HTTP client to swap, use `PqcHttpClient` directly. `PqcConfig.platformDefault(context, ...)` gives you OkHttp-aligned defaults so you only have to specify what's different.

```kotlin
import io.github.sriharsha_y.pqc.*
import kotlinx.coroutines.runBlocking

val pqc = PqcHttpClient(
    PqcConfig.platformDefault(
        context = applicationContext,
        pinnedDomains = CertPins.pinnedDomains,
        userAgent = "MyApp/1.0",
        redirectPolicy = RedirectPolicy.SameOriginOnly,
    )
)

// Suspending call from a coroutine
suspend fun fetchBalance(): String {
    val resp = pqc.request(HttpRequest(
        method = HttpMethod.GET,
        url = "https://api.bank.example/accounts/123/balance",
        headers = mapOf("Authorization" to listOf("Bearer $token")),
        body = null,
        timeoutMs = null,
    ))
    // resp is `PqcResponse` — streaming-first like OkHttp ResponseBody.
    // `bytes()` is the buffered convenience matching `body.bytes()`;
    // for large downloads loop on `readChunk()` to keep heap bounded.
    return String(resp.bytes(), Charsets.UTF_8)
}

// Streaming large downloads to disk without buffering the whole body
suspend fun downloadLargeFile(url: String, dest: java.io.File) {
    val resp = pqc.request(HttpRequest(
        method = HttpMethod.GET,
        url = url,
        headers = emptyMap(),
        body = null,
        timeoutMs = null,
    ))
    if (resp.status() != 200.toUShort()) error("HTTP ${resp.status()}")
    dest.outputStream().use { out ->
        while (true) {
            val chunk = resp.readChunk() ?: break
            out.write(chunk)
        }
    }
}

// Cancellation — UniFFI 0.29 does NOT propagate coroutine cancellation
// into Rust. Call `resp.cancel()` explicitly when you want to abort a
// download mid-stream. Idempotent.
//
//   val resp = pqc.request(req)
//   try {
//       resp.bytes()
//   } finally {
//       resp.cancel()  // safe even after bytes(); idempotent
//   }
//
// Dropping the `PqcResponse` reference also aborts when GC reclaims it,
// but explicit `cancel()` releases the connection immediately.

// Blocking adapter for Java / legacy code
fun fetchBalanceBlocking() = runBlocking { fetchBalance() }
```

`PqcHttpClient` is a UniFFI-generated class; `request(...)` is a `suspend fun` in Kotlin and a `Future`-style call in Java (UniFFI's Java compatibility layer).

## 7. ProGuard / R8

UniFFI uses JNI; keep the generated bindings and JNA's native methods:

```proguard
# proguard-rules.pro
-keep class io.github.sriharsha_y.pqc.** { *; }
-keep class com.sun.jna.** { *; }
-keepclasseswithmembers class * { native <methods>; }
```

## 8. ABI strategy

Ship as an App Bundle so each device only downloads its ABI's `.so`. `arm64-v8a` is the only required ABI for modern devices; `armeabi-v7a` is optional (small 32-bit ARM tail in some emerging markets); `x86_64` is for emulators.

## 9. Verification

Every network response reports the TLS handshake it came over:

```kotlin
val resp = pqc.request(/* … */)
resp.tlsVersion()          // "TLSv1.3" (null for a cache hit)
resp.keyExchangeGroup()    // "X25519MLKEM768", or "x25519" if the server fell back
resp.isPostQuantum()       // true / false; null for a cache hit
```

The group is the latest handshake with that host, which is the connection's own unless several connections to the host negotiated differently. To cross-check from the **server's** side, Cloudflare's `/cdn-cgi/trace` reports it as the `kex=` line:

```kotlin
val resp = pqc.request(HttpRequest(
    method = HttpMethod.GET,
    url = "https://pq.cloudflareresearch.com/cdn-cgi/trace",
    headers = emptyMap<String, List<String>>(), body = null, timeoutMs = 5000UL,
))
val kex = String(resp.bytes()).lineSequence()
    .firstOrNull { it.startsWith("kex=") }?.removePrefix("kex=")
android.util.Log.i("PQC", "kex=$kex alpn=${resp.negotiatedProtocol()}")
// kex == "X25519MLKEM768" → post-quantum; "X25519" → classical.
// `negotiatedProtocol()` is per-request ("h2", "http/1.1").
```

### Strict post-quantum mode (`requirePostQuantum`)

By default the client offers `X25519MLKEM768` first and falls back to classical `X25519` when a server can't do post-quantum, so nothing breaks. Set `requirePostQuantum = true` to refuse that fallback: the client then speaks TLS 1.3 only, offers only post-quantum key exchanges (`X25519MLKEM768`, `SecP256r1MLKEM768`, `MLKEM1024`), and a server without one fails with `PqcException.PqUnavailable` before any request data is sent. It applies to every host the client talks to, redirect targets included; for strict-only-for-some-hosts, create a second `PqcHttpClient` for those hosts. Only the key exchange is post-quantum: certificates are still RSA/ECDSA, verified by the OS.

For production verification use Wireshark on a USB-tethered device — filter `tls.handshake.type == 1` and inspect the `key_share` extension for group `0x11EC`. ClientHello is unencrypted; no decryption needed.

For fleet-level telemetry, query Akamai DataStream 2 (or your edge's TLS observability) for the negotiated named group per request, broken down by client OS and app version.

## 10. SPKI cert pinning — how to compute hashes

`PqcConfig.pinnedDomains` is a **per-host** pin map: a `List<CertPin>` where each entry binds a hostname to the SPKI hashes accepted for it.

```kotlin
PqcConfig.platformDefault(
    context = context,
    pinnedDomains = listOf(
        CertPin(
            host = "api.example.com",
            includeSubdomains = false,
            spkiSha256 = listOf(
                "YLh1dUR9y6Kja30RrAn7JKnbQG/uEtLMkBgFF2Fuihg=",  // current intermediate
                "Vjs8r4z+80wjNcr1YKepWQboSIRi63WsWXhIMN+eWys=",  // backup intermediate
            ),
            expiration = "2027-01-01",  // optional; pins disable (fail-open) on/after this date
        ),
        // A different host can carry a completely different pin set:
        CertPin(host = "vault.example.com", includeSubdomains = true, spkiSha256 = listOf(/* … */)),
    ),
)
```

Each `spkiSha256` is a base64-encoded SHA-256 hash of a certificate's **Subject Public Key Info** (SPKI) — the same format used by RFC 7469 and Cronet's `addPublicKeyPins`. Both standard (`+`/`/`) and URL-safe (`-`/`_`) alphabets are accepted, with or without padding.

**Pinning is scoped per host.** A connection is pin-checked only against the entries whose `host` matches its SNI (exact, case-insensitive; or any subdomain when `includeSubdomains = true`). **A host with no matching entry is not pinned** — so pinning `api.example.com` never breaks requests to an unpinned CDN on the same client. To disable pinning entirely, pass an empty `pinnedDomains` list — *not* an entry with an empty `spkiSha256`, which is rejected at construction (an empty pin set would silently un-pin its host). IP-literal hosts are never pinned (matching is by hostname only). This mirrors Android's `NetworkSecurityConfig` `<domain>`/`<pin-set>` and Apple's `NSPinnedDomains`.

Within a matched host, a pin matches when **the leaf has one of that host's SPKI hashes, or the leaf verifiably chains to a certificate in the server's chain that has one**. That's the same semantics as OkHttp's `CertificatePinner`, which pins against a cleaned, validated chain. For an intermediate (or presented root) pin, the library builds the path from the leaf to the pinned certificate, checking each signature and validity period, with that certificate as the only trust anchor. A pinned intermediate that is merely *present* in the server's list doesn't count. Otherwise an attacker holding any OS-trusted certificate for your host could append your public intermediate and pass. Fixed in the release after v0.13.0; earlier versions accepted presence alone, so upgrade if you pin intermediates.

A pinned **root** only matches if the server sends it in its chain, which most servers don't. That's one more reason not to pin roots (see below).

Compute from a live server (use `-showcerts` to also see the intermediate, the 2nd cert in the chain):

```sh
openssl s_client -servername api.example.com -connect api.example.com:443 < /dev/null 2>/dev/null \
  | openssl x509 -pubkey -noout \
  | openssl pkey -pubin -outform der \
  | openssl dgst -sha256 -binary \
  | base64
```

Compute from a cert file:

```sh
openssl x509 -in cert.pem -pubkey -noout \
  | openssl pkey -pubin -outform der \
  | openssl dgst -sha256 -binary \
  | base64
```

**Recommended: pin your issuing intermediate CA.** Its key has a multi-year lifespan and is far more specific than a public root, so the leaf can rotate freely (CA-forced reissue, ACME renewal) without an app update. Pinning the leaf alone is the most fragile option — a single reissue without a matching pin already shipped will brick the app.

**Always pin at least two hashes** (e.g. the current intermediate + a backup intermediate, or a pre-deployed next leaf), with a rotation playbook documented for cert renewal. **Never pin a public root** (e.g. ISRG Root X1): every cert that root issues would satisfy the pin, defeating the guarantee.

The verifier layers SPKI pinning **on top of** the system trust verification — both must pass. If either fails, the handshake is rejected with `PqcError.PinningFailure`.

### Pin expiration (optional, fail-open)

Each `CertPin` accepts an optional `expiration = "YYYY-MM-DD"` (interpreted at **00:00 UTC**). On or after that date the host's pins are treated as absent and the connection falls back to normal platform trust — i.e. **pinning fails *open*, not closed**. This is the exact semantics of Android's `<pin-set expiration>` and TrustKit's `kTSKExpirationDate`: a safety valve so an app whose users have stopped taking updates isn't permanently bricked once the pinned key rotates. Omit it and the pins never expire (OkHttp / `NSPinnedDomains` behavior).

- Set it **≥ 12 months out** and renew it on your normal release cadence, ahead of the date.
- A malformed date fails `PqcHttpClient(...)` construction with `PqcException.InvalidRequest` — it never silently means "never expires".
- **Trade-off:** once expired, that host no longer rejects a user-installed / MITM cert (see the trust model below). Expiration trades a hard availability floor for a window of reduced pinning protection — pick the date accordingly.

### Trust model — what pinning does and does not protect against

Be precise about the threat model so you don't over-trust this:

- **User-installed / MITM CAs (on the wire):** A pinned host **rejects** a proxy/MITM cert even when the device trusts the interceptor's CA — the attacker's cert can't reproduce your pinned key. **This is pinning's job, and it's the cross-platform defense** against a Charles/Burp/mitmproxy/corporate-MITM root. (For an *un-pinned* host, see the note below.)
- **This crate trusts user-installed CAs by default, and bypasses `NetworkSecurityConfig`.** Unlike OkHttp/`HttpsURLConnection`, the Rust client validates with `rustls-platform-verifier`, which builds trust from `AndroidCAStore` (**system + user** CAs) and runs its own path validation — it does **not** consult your app's `res/xml/network_security_config.xml`. So the Android-7+ "ignore user CAs by default" behavior and any `<trust-anchors>`/`<pin-set>` you declare there do **not** apply to traffic through this client. **Use `pinnedDomains` here**, not NSC, to pin or to defend against user-installed CAs.
- **Not anti-tampering.** Pinning protects the *connection*; it is not a device-integrity control. An attacker who controls the device — root + Frida, or a repackaged/re-signed APK with a Frida gadget — can hook out *any* client-side check (ours included, though our pin check living in a stripped native `.so` rather than a JVM `CertificatePinner` defeats the off-the-shelf "universal" bypass scripts and forces hand reversing). If you need assurance that a genuine, untampered app is talking to your server, that is the job of **server-side attestation** (Play Integrity API), layered *above* this library — out of scope here.

## 11. Response caching (opt-in)

The Rust core can cache HTTP responses (RFC 9111), so repeat GETs are served without a network round-trip — the same idea as an OkHttp `Cache`, but it lives in the core because the core owns the socket (OkHttp's own `Cache` is bypassed by the interceptor, see §5). It is **off by default**. Enable it per client:

```kotlin
import java.io.File

val httpCacheDir = File(context.cacheDir, "pqc-http").absolutePath
val config = PqcConfig(
    // … existing fields …
    redirectPolicy = RedirectPolicy.SameOriginOnly,
    enableCache = true,
    cacheDir = httpCacheDir,                // required on Android — no dir, no cache
    maxCacheBytes = 10uL * 1024u * 1024u,   // 10 MiB, like a typical OkHttp Cache; null → 20 MiB
)

// On logout / session end, drop everything (also good for a "Clear cache" button):
client.clearCache()
val bytes: ULong = client.cacheSizeBytes()  // e.g. to render "Clear cache (1.2 MB)"
```

**Use exactly one cache.** Leave OkHttp's `Cache` unset when this is enabled — the interceptor already bypasses it, so the core's cache is the single source of truth and there's no double storage.

### What gets cached

Cacheability is decided by method + status + cache headers, not by extension or `Content-Type`. It's a **private** cache (`shared = false`), with one deliberate difference from OkHttp and `URLCache`: **credentialed traffic is never cached.**

- **Credentialed requests bypass the cache entirely:** any request carrying `Authorization`, `Proxy-Authorization` or `Cookie` is neither served from nor written to it.
- **Cookie-setting responses aren't stored:** any response with `Set-Cookie` stays out of the cache.
- **Why:** the cache's RFC 9111 policy record keeps the full request and response headers, so a cached authenticated response would put the bearer token or cookie on disk in plaintext. iOS `Cache.db` leaking session tokens is a common pentest finding, and OWASP's guidance is to keep session data out of caches.
- **Trade-off:** authenticated GETs (e.g. images behind a bearer token) are fetched every time. If you need those cached, cache them yourself, in encrypted storage.
- **Upgrade cleanup:** the first cache use after upgrading wipes caches written by earlier versions, since they may hold persisted credentials.
- **Still recommended:** `Cache-Control: no-store` on sensitive endpoints, and `clearCache()` on logout.

**Memory-only caches** (no `cacheDir`) don't store responses without a `Content-Length` (chunked). Buffering an unbounded body to decide cacheability could exhaust memory.

### Notes / behavior vs. native

- **Builds:** only effective in artifacts built with the `cache` cargo feature (the official release builds enable it). In a feature-less build, `enableCache = true` makes the constructor throw `PqcError.InvalidRequest`, and `clearCache`/`cacheSizeBytes` are inert.
- **Eviction** is by insertion time (FIFO) once `maxCacheBytes` is exceeded — a close approximation of OkHttp's LRU (the disk store exposes no access time).
- **Diagnostic header:** every response that flows through the cache layer carries `x-pqc-cache-hit: true` (served from the mem or disk tier) or `x-pqc-cache-hit: false` (cache miss). Absent when the cache layer wasn't engaged (`enableCache = false`). Useful for verifying cache behaviour at runtime; consumers can ignore it.
- **Security:** a cache *hit* serves bytes without a TLS handshake, so the PQC / pinning guarantees re-apply only on a miss or revalidation. That's expected and matches every HTTP cache.

## 12. DNS resolver — `dnsResolver` (opt-in)

By default the client uses libc `getaddrinfo` driven on tokio's blocking pool. On Android this **honors the user-configured Private DNS (DNS-over-TLS) setting** in *Settings → Network & internet → Private DNS*. Most apps want this — leave `dnsResolver` unset.

Set `dnsResolver = DnsResolver.Hickory` to switch to the bundled `hickory-dns` async resolver. This enables **RFC 8305 Happy Eyeballs** — concurrent IPv4/IPv6 connection racing, materially faster on dual-stack networks where one address family is broken (common on some cellular carriers). The trade-off: **hickory bypasses the system Private DNS setting**, so consumers whose users depend on DoT for privacy or enterprise policy should leave the resolver at the default `System`.

```kotlin
val config = PqcConfig(
    // ...
    dnsResolver = DnsResolver.Hickory,  // opt-in for Happy Eyeballs
)
```

## 13. Streaming upload bodies — `BodyProvider` (large file uploads)

If you're using `PqcInterceptor` (§3), large uploads are handled automatically: OkHttp `RequestBody` instances with `contentLength() > 64 KiB` or unknown length route through an internal `BodyProvider` adapter that streams chunk-by-chunk via `okio.Pipe`. **Peak memory tracks one chunk (~64 KiB)**, not the file size — matches OkHttp's `RequestBody.writeTo()` semantics.

For consumers calling `PqcHttpClient` directly (Section 6), implement `BodyProvider` in Kotlin and set `HttpRequest.bodyStream`:

```kotlin
import io.github.sriharsha_y.pqc.BodyProvider
import io.github.sriharsha_y.pqc.HttpRequest
import io.github.sriharsha_y.pqc.HttpMethod
import io.github.sriharsha_y.pqc.PqcException
import java.io.InputStream

class StreamBodyProvider(private val stream: InputStream) : BodyProvider {
    private val buf = ByteArray(64 * 1024)
    @Volatile private var closed = false

    override fun nextChunk(): ByteArray? {
        if (closed) return null
        val n = try { stream.read(buf) }
                catch (t: Throwable) {
                    throw PqcException.InvalidRequest("read failed: ${t.message}")
                }
        if (n <= 0) { close(); return null }
        return buf.copyOf(n)
    }

    override fun cancel() {
        // Idempotent — Rust calls this on upload abort. Release the fd
        // immediately instead of waiting for the binding handle to drop.
        if (!closed) { closed = true; try { stream.close() } catch (_: Throwable) {} }
    }

    private fun close() = cancel()
}

val fileStream = file.inputStream()
val resp = runBlocking {
    pqc.request(HttpRequest(
        method = HttpMethod.POST,
        url = "https://api.example.com/upload",
        headers = mapOf("Content-Type" to listOf("application/octet-stream")),
        body = null,                                  // ← mutually exclusive
        bodyStream = StreamBodyProvider(fileStream),  // ← stream
        bodyStreamLength = file.length().toULong(),   // optional Content-Length;
                                                      //   null → chunked encoding
        timeoutMs = null,
    ))
}
```

`nextChunk()` is invoked from Rust via tokio `spawn_blocking`, so blocking reads (`InputStream.read`, file I/O) are safe. `cancel()` is called when the upload aborts (network error, caller dropped the request, server closed mid-stream) — implement it to release file descriptors and other resources. **Streaming bodies are not retry-safe** — once consumed, they can't be replayed; construct a fresh `BodyProvider` if you need to retry.

## 14. Tuning knobs

Beyond the basics in §3, `PqcConfig` exposes the following knobs (all optional, named args on `PqcConfig(...)` or `PqcConfig.platformDefault(...)`):

| Field | Default | Notes |
|---|---|---|
| `readIdleTimeoutMs` | `null` | Per-read idle timeout — kills a stalled stream without burning the total `defaultTimeoutMs` budget. Mirrors OkHttp's `readTimeout`. Recommended: 10–30 s for APIs, 60 s+ for large file downloads. |
| `maxInflightTotal` | `64U` | Global concurrent-request cap. `null` disables. Matches OkHttp `Dispatcher.maxRequests`. |
| `maxInflightPerHost` | `5U` | Per-host concurrent-request cap. `null` disables. Matches OkHttp `Dispatcher.maxRequestsPerHost`. |
| `maxMemoryCacheBytes` | `null` (= 4 MiB) | In-memory LRU tier for the response cache, **enabled by default on Android too**. Set to `0uL` for OkHttp-style disk-only behavior (OkHttp's bundled `Cache` is disk-only because its `Cache` class is `final`, not for a fundamental Android reason). |
| `dnsResolver` | `null` (= `System`) | See §12. |
| `proxyUrl` | `null` | Debug proxy — see §15. |

## 15. Debugging — routing through Charles / Proxyman / Burp (`proxyUrl`)

Because the Rust client runs its **own** TLS stack (rustls), it bypasses the platform networking layer — so web-debugging proxies don't observe it the way they observe `OkHttp`/`HttpURLConnection` traffic.

Set `proxyUrl` to route every request through your proxy so those tools can capture it:

```kotlin
val config = PqcConfig.platformDefault(
    context = appContext,
    pinnedDomains = emptyList(),             // pinning OFF so the proxy CA is accepted
    proxyUrl = "http://192.168.1.5:8888",    // your machine's LAN IP + proxy port
)
```

Two prerequisites for HTTPS interception to actually work (identical to inspecting OkHttp):

1. **Install + fully trust the proxy CA as a user cert** on the device (Settings → install the CA, then confirm it under user credentials). That's all the Rust client needs: it validates against `AndroidCAStore` (system + **user**) and **does not consult `network_security_config`**, so — unlike OkHttp — you do **not** need a `<debug-overrides><trust-anchors><certificates src="user"/>` entry for *this* client to accept the proxy CA. (You'd still add that NSC override if you also want the platform stack / WebView / other libraries in your debug build to trust it.)
2. **Leave pinning off** for the build you're debugging (empty `pinnedDomains`) — an active SPKI pin will (correctly) reject the proxy's MITM cert regardless of the trusted CA.

Notes:
- Use your machine's **LAN IP**, not `localhost`/`10.0.2.2` (the latter only for the emulator loopback). Embedded credentials are honored (`http://user:pass@host:port`); a bare `host:port` is treated as `http://`, and only an unparseable value fails `PqcHttpClient(config)` with `PqcError.InvalidRequest`.
- With `proxyUrl` `null` the client connects directly. It does not use the device's Wi-Fi proxy setting, and it ignores the `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` environment variables (process-wide state any linked SDK could set).
- This is the supported way to inspect Rust-stack traffic; JS-XHR inspectors (Reactotron/Flipper) only see RN's JS layer and show incomplete URLs for these requests. **Leave `proxyUrl` `null` in production.**

## 16. Consuming from Java (not Kotlin)

The Kotlin-only sugar (`PqcConfig.platformDefault`, default-arg shortcuts, `suspend fun` on `PqcHttpClient.request`) interoperates with Java but requires a few adjustments:

- **`PqcConfig.platformDefault(...)`** is a top-level extension function on `PqcConfig.Companion`. From Java it lives at `PqcConfigDefaultsKt.platformDefault(context, …)`. Kotlin default-arg synthesis isn't exposed to Java, so **you must pass every parameter explicitly**; pass `null` for the optional `*_ms` / pin / UA / etc. parameters where you want the defaults to apply. Easier alternative: build a `PqcConfig` via its full constructor (UniFFI-generated; all fields visible from Java).
- **`PqcHttpClient.request(req)` is `suspend fun`**, which UniFFI 0.29 does **not** auto-bridge to Java (no `CompletableFuture` variant is generated). Write a small Kotlin facade and call it from Java:
   ```kotlin
   // PqcClientJavaBridge.kt
   import kotlinx.coroutines.GlobalScope
   import kotlinx.coroutines.future.future
   import java.util.concurrent.CompletableFuture

   object PqcClientJavaBridge {
       @JvmStatic
       fun requestAsync(client: PqcHttpClient, req: HttpRequest): CompletableFuture<PqcResponse> =
           GlobalScope.future { client.request(req) }
   }
   ```
   Add `implementation("org.jetbrains.kotlinx:kotlinx-coroutines-jdk8:1.7.x")` once. From Java: `PqcClientJavaBridge.requestAsync(client, req).get()` (blocking) or `.thenApply(...)` (callback). Calling the raw `suspend fun` from Java requires hand-constructing a `Continuation` — possible but error-prone; keep the suspension boundary on the Kotlin side.
- **`PqcException` is sealed** in Kotlin; Java sees it as a regular exception hierarchy (`PqcException.Network`, `PqcException.Tls`, `PqcException.PinningFailure`, `PqcException.TrustVerification`, `PqcException.Timeout`, `PqcException.InvalidRequest`, `PqcException.PqUnavailable`). Catch the base or the specific subclass.
- **`PqcInterceptor` subclassing from Java** works — it's a Kotlin `open class`. Override `makeConfig(Context)` to return your `PqcConfig`. The interceptor is then added to OkHttp via `OkHttpClient.Builder.addInterceptor(pqcInterceptor)` the same way as in Kotlin.
- **`BodyProvider` is a Kotlin interface** with two methods (`nextChunk(): ByteArray?` and `cancel(): Unit`); Java implementations are straightforward — implement both.

## 17. Certificate revocation (CRL) on Android

**Most apps need this one-time setup.** Without it, requests to servers whose certificates come from Let's Encrypt, Google Trust Services or SSL.com fail with `PqcError.TrustVerification`. That covers a large share of the web, including `pq.cloudflareresearch.com`.

### Why

Certificate validation goes through Android's own trust manager (via `rustls-platform-verifier`). On API 24+ it also checks whether the server's certificate has been revoked. Most public CAs no longer run OCSP. They publish **CRLs over plain `http://`** instead (CRLs are signed by the CA, so plain HTTP doesn't let an attacker forge one). Android's default cleartext policy (targetSdk 28+) blocks those downloads. The verifier then reports the certificate as revoked, and the request fails. Servers that staple an OCSP response, and private-CA chains, are not affected. See [rustls-platform-verifier#221](https://github.com/rustls/rustls-platform-verifier/issues/221).

The AAR ships the fix as an **opt-in** resource, `@xml/pqc_network_security_config`. It allows cleartext to the CRL distribution hosts of the CAs in the Common CA Database (generated upstream), and nothing else. We don't apply it automatically: a library-declared `android:networkSecurityConfig` would break the manifest merge for every app that already has one.

### Setup — app without its own network security config

```xml
<!-- app/src/main/AndroidManifest.xml -->
<application
    android:networkSecurityConfig="@xml/pqc_network_security_config"
    ... >
```

### Setup — app with an existing network security config

Copy the `<domain-config cleartextTrafficPermitted="true">` block from [`android/src/main/res/xml/pqc_network_security_config.xml`](../android/src/main/res/xml/pqc_network_security_config.xml) (use the file at the tag matching your library version) into your own config. It's a separate `<domain-config>`, so it doesn't interact with your existing domain rules or pins. Refresh it when you upgrade the library; the host list tracks the CAs' published CRL locations.

### React Native and other debug builds that use cleartext

Once any network security config is set, Android **ignores `android:usesCleartextTraffic`**. Verified on API 36: with the config set, `usesCleartextTraffic="true"` no longer allows cleartext to `10.0.2.2`. React Native debug builds rely on that attribute to reach Metro, so they would lose their dev server. Shadow the library's resource in the **debug** source set only:

```xml
<!-- android/app/src/debug/res/xml/pqc_network_security_config.xml -->
<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
  <!-- Debug builds only: Metro over cleartext. Also covers the CRL hosts. -->
  <base-config cleartextTrafficPermitted="true" />
</network-security-config>
```

App resources override library resources of the same name, per build variant. So debug builds get this permissive file, and release builds keep the library's CRL-only allowlist.

### Checking it took effect

`PqcAndroidInit.init()` logs a warning under the `PqcAndroidInit` tag when CRL downloads are blocked. You can also assert it, for example in an instrumentation test:

```kotlin
check(PqcAndroidInit.isCrlFetchPermitted()) { "CRL allowlist not applied" }
```

> **Debug builds on slow emulators.** In a *debuggable* build on a slow emulator, the first certificate verification in a process (cold JVM trust manager plus CRL download) can take long enough that the server abandons the handshake. The request then fails with `PqcError.Network` ("connection closed"), and later requests in the same process succeed. Non-debuggable release builds on the same emulator completed the handshake in under a second. If you see this, test with a release build or a physical device before suspecting the library.
