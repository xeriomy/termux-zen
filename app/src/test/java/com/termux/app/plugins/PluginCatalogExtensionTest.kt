package com.termux.app.plugins

import com.google.common.io.BaseEncoding
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.PrivateKey
import java.security.Signature

/** Tests for the additive revocation list and dual-key pin extension of API v2. */
class PluginCatalogExtensionTest {

    private fun entry(id: String = "com.example.repo", version: String = "1.0.0"): JSONObject = JSONObject()
        .put("id", id)
        .put("name", "Repo Plugin")
        .put("version", version)
        .put("types", JSONArray().put("theme"))
        .put("url", "https://plugins.example/repo-$version.zip")
        .put("sha256", "0".repeat(64))
        .put("size", 1234)

    private fun revoked(id: String, affected: String? = null, reason: String? = null): JSONObject =
        JSONObject().put("id", id).apply {
            if (affected != null) put("affected", affected)
            if (reason != null) put("reason", reason)
        }

    private fun catalogJson(revokedList: JSONArray? = null, vararg entries: JSONObject): String = JSONObject()
        .put("schemaVersion", 2)
        .put("repository", "Test repo")
        .put("plugins", JSONArray().apply { entries.forEach { put(it) } })
        .apply { if (revokedList != null) put("revoked", revokedList) }
        .toString()

    private fun repo(vararg pins: String): PluginRepository =
        PluginRepository("https://plugins.example", pins.toList())

    private fun keyPair(): KeyPair =
        KeyPairGenerator.getInstance("RSA").apply { initialize(2048) }.generateKeyPair()

    private fun sign(bytes: ByteArray, private: PrivateKey): ByteArray = BaseEncoding.base64().encode(
        Signature.getInstance("SHA256withRSA").apply {
            initSign(private)
            update(bytes)
        }.sign()
    ).toByteArray()

    private fun b64(pair: KeyPair): String = BaseEncoding.base64().encode(pair.public.encoded)

    private fun expectReject(text: String, fragment: String) {
        try {
            repo().parseCatalog(text)
            fail("expected rejection for $fragment")
        } catch (e: PluginException) {
            assertTrue("message was: ${e.message}", e.message?.contains(fragment) == true)
        }
    }

    @Test
    fun oldFormatCatalogHasNoRevocationsAndVerifiesWithOnePin() {
        val pair = keyPair()
        val bytes = catalogJson(null, entry()).toByteArray()
        val catalog = repo().parseCatalog(String(bytes))
        assertTrue(catalog.revocations.isEmpty())
        assertNull(catalog.entries[0].revoked)
        assertFalse(catalog.isRevoked("com.example.repo", Semver.parse("1.0.0")!!))
        repo(b64(pair)).verifySignature(bytes, sign(bytes, pair.private)) // unchanged behavior
    }

    @Test
    fun parsesRevocationListAndFlagsOnlyMatchingEntry() {
        val list = JSONArray().put(revoked("com.example.repo", "=1.0.0", "bad release"))
        val catalog = repo().parseCatalog(catalogJson(list, entry("com.example.repo", "1.0.0"),
            entry("com.example.other", "1.0.0")))
        assertEquals(1, catalog.revocations.size)
        assertEquals("bad release", catalog.entries[0].revoked?.reason)
        assertNull(catalog.entries[1].revoked)
        assertTrue(catalog.isRevoked("com.example.repo", Semver.parse("1.0.0")!!))
        assertFalse(catalog.isRevoked("com.example.repo", Semver.parse("1.0.1")!!))
        // A revocation naming an id absent from plugins still applies to installed copies.
        val removed = repo().parseCatalog(catalogJson(
            JSONArray().put(revoked("com.example.gone", null, "compromised"))))
        assertTrue(removed.isRevoked("com.example.gone", Semver.parse("9.9.9")!!))
    }

    @Test
    fun revokedArtifactIsRefusedBeforeAnyDownload() {
        val list = JSONArray().put(revoked("com.example.repo", "=1.0.0", "compromised build"))
        val entry = repo().parseCatalog(catalogJson(list, entry())).entries[0]
        try {
            repo().downloadArtifact(entry)
            fail("expected revoked artifact rejection")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("revoked"))
            assertTrue(e.message!!.contains("compromised build"))
        }
    }

    @Test
    fun affectedConstraintGrammarAndSemanticsAreExact() {
        val v = { s: String -> Semver.parse(s)!! }
        val all = PluginRepository.Revocation("com.example.repo", null, null)
        assertTrue(all.matches("com.example.repo", v("7.8.9")))
        assertFalse(all.matches("com.example.other", v("7.8.9")))
        assertTrue(PluginRepository.Revocation("com.example.repo", "*", null)
            .matches("com.example.repo", v("7.8.9")))
        assertTrue(PluginRepository.Revocation("com.example.repo", "<2.0.0", null)
            .matches("com.example.repo", v("1.9.9")))
        assertFalse(PluginRepository.Revocation("com.example.repo", "<2.0.0", null)
            .matches("com.example.repo", v("2.0.0")))
        assertTrue(PluginRepository.Revocation("com.example.repo", "<=2.0.0", null)
            .matches("com.example.repo", v("2.0.0")))
        assertTrue(PluginRepository.Revocation("com.example.repo", ">=2.0.0", null)
            .matches("com.example.repo", v("2.0.1")))
        assertTrue(PluginRepository.Revocation("com.example.repo", ">2.0.0", null)
            .matches("com.example.repo", v("2.0.1")))
        assertFalse(PluginRepository.Revocation("com.example.repo", ">2.0.0", null)
            .matches("com.example.repo", v("2.0.0")))
        // Precedence: prerelease is below the release; build metadata is ignored for "=".
        assertFalse(PluginRepository.Revocation("com.example.repo", ">=2.0.0", null)
            .matches("com.example.repo", v("2.0.0-rc.1")))
        assertTrue(PluginRepository.Revocation("com.example.repo", "=2.0.0", null)
            .matches("com.example.repo", v("2.0.0+build.5")))
    }

    @Test
    fun malformedRevocationEntriesFailClosed() {
        val base = JSONArray().put(revoked("com.example.repo", "=1.0.0", "reason"))
        expectReject(catalogJson(base.put(revoked("com.example.repo", "<=2.0.0"))), "duplicate")
        expectReject(catalogJson(JSONArray().put(revoked("Bad.Id"))), "invalid id")
        expectReject(catalogJson(JSONArray().put(revoked("com.example.repo").put("surprise", 1))), "unknown field")
        for (bad in listOf("1.0.0", "==1.0.0", "<= 1.0.0", "~1.0.0", ">=1", "* ", "x")) {
            expectReject(catalogJson(JSONArray().put(revoked("com.example.repo", bad))), "affected")
        }
        expectReject(catalogJson(JSONArray().put(revoked("com.example.repo", "a".repeat(73)))), "72")
        expectReject(catalogJson(JSONArray().put(revoked("com.example.repo", null, ""))), "reason")
        expectReject(catalogJson(JSONArray().put(
            JSONObject().put("id", "com.example.repo").put("reason", 1)
        )), "string")
        val many = JSONArray()
        repeat(ZenApi.MAX_REVOKED_ENTRIES + 1) { many.put(revoked("com.example.p$it")) }
        expectReject(catalogJson(many), "revocations")
    }

    @Test
    fun twoPinsAcceptEitherKeyAndRejectTheRest() {
        val first = keyPair()
        val second = keyPair()
        val stranger = keyPair()
        val bytes = catalogJson(null, entry()).toByteArray()

        repo(b64(first), b64(second)).verifySignature(bytes, sign(bytes, first.private))
        repo(b64(first), b64(second)).verifySignature(bytes, sign(bytes, second.private))
        try {
            repo(b64(first), b64(second)).verifySignature(bytes, sign(bytes, stranger.private))
            fail("expected rejection of an untrusted key")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("does not match"))
        }
    }

    @Test
    fun secondaryPinNeedsNoPrimaryAndEmptyPinsFailClosed() {
        val second = keyPair()
        val bytes = catalogJson(null, entry()).toByteArray()
        repo("", b64(second)).verifySignature(bytes, sign(bytes, second.private))
        try {
            repo("", "").verifySignature(bytes, sign(bytes, second.private))
            fail("expected no-pin rejection")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("no pinned repository key"))
        }
    }

    @Test
    fun malformedOrWeakPinFailsClosedEvenWithAGoodPin() {
        val good = keyPair()
        val weak = KeyPairGenerator.getInstance("RSA").apply { initialize(1024) }.generateKeyPair()
        val bytes = catalogJson(null, entry()).toByteArray()
        try {
            repo(b64(good), b64(weak)).verifySignature(bytes, sign(bytes, good.private))
            fail("expected weak-key rejection")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("2048"))
        }
        try {
            repo(b64(good), "not-base64").verifySignature(bytes, sign(bytes, good.private))
            fail("expected invalid-pin rejection")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("invalid"))
        }
    }

    @Test
    fun tamperedIndexFailsWithTwoPins() {
        val first = keyPair()
        val second = keyPair()
        val original = catalogJson(null, entry()).toByteArray()
        val signature = sign(original, second.private)
        try {
            repo(b64(first), b64(second)).verifySignature(
                catalogJson(null, entry().put("name", "Evil")).toByteArray(), signature
            )
            fail("expected tamper rejection")
        } catch (e: PluginException) {
            assertTrue(e.message!!.contains("does not match"))
        }
    }
}
