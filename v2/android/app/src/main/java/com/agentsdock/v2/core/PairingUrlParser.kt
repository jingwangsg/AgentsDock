package com.agentsdock.v2.core

import org.json.JSONObject
import java.net.URI
import java.net.URLDecoder

data class ParsedPairingConfig(
    val name: String,
    val serverUrl: String,
    val accessToken: String,
    val quicAddr: String? = null,
    val certFingerprintSha256: String? = null
)

/**
 * Parses AgentsDock Hub pairing strings in three supported formats:
 *  1. Deep link: `agentsdock://pair?url=http%3A%2F%2F...&token=...&quic=...&fp=...&name=...`
 *  2. Direct HTTP(S) URL with optional query/fragment token: `https://host:7851/#token=...`
 *  3. JSON clipboard payload: `{"url":"http://...","token":"...","quic_addr":"...","name":"..."}`
 */
object PairingUrlParser {
    fun parse(raw: String): ParsedPairingConfig? {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) return null

        if (trimmed.startsWith("{")) {
            return parseJson(trimmed)
        }

        val uri = try {
            URI(trimmed)
        } catch (_: Throwable) {
            return null
        }
        val scheme = uri.scheme?.lowercase() ?: return null
        return when (scheme) {
            "agentsdock" -> {
                val params = parseQueryParams(uri.rawQuery) + parseQueryParams(uri.rawFragment)
                val targetUrl = params["url"] ?: params["server_url"] ?: params["serverUrl"] ?: return null
                if (!UrlPolicy.isAllowedHttpUrl(targetUrl)) return null
                ParsedPairingConfig(
                    name = params["name"]?.takeIf { it.isNotBlank() } ?: hostLabel(targetUrl),
                    serverUrl = targetUrl.trimEnd('/'),
                    accessToken = params["token"] ?: params["access_token"] ?: params["accessToken"] ?: "",
                    quicAddr = (params["quic"] ?: params["quic_addr"] ?: params["quicAddr"])?.takeIf { it.isNotBlank() },
                    certFingerprintSha256 = (params["fp"] ?: params["fingerprint"] ?: params["cert_fingerprint_sha256"])?.takeIf { it.isNotBlank() }
                )
            }
            "http", "https" -> {
                if (!UrlPolicy.isAllowedHttpUrl(trimmed)) return null
                val params = parseQueryParams(uri.rawQuery) + parseQueryParams(uri.rawFragment)
                val cleanBase = buildString {
                    append(scheme).append("://").append(uri.host)
                    if (uri.port > 0) append(":").append(uri.port)
                    val p = uri.path?.trimEnd('/') ?: ""
                    if (p.isNotEmpty()) append(p)
                }
                ParsedPairingConfig(
                    name = params["name"]?.takeIf { it.isNotBlank() } ?: hostLabel(cleanBase),
                    serverUrl = cleanBase,
                    accessToken = params["token"] ?: params["access_token"] ?: params["accessToken"] ?: "",
                    quicAddr = (params["quic"] ?: params["quic_addr"])?.takeIf { it.isNotBlank() },
                    certFingerprintSha256 = (params["fp"] ?: params["fingerprint"])?.takeIf { it.isNotBlank() }
                )
            }
            else -> null
        }
    }

    private fun parseJson(raw: String): ParsedPairingConfig? {
        val obj = try {
            JSONObject(raw)
        } catch (_: Throwable) {
            return null
        }
        val url = obj.optNullableString("url")
            ?: obj.optNullableString("server_url")
            ?: obj.optNullableString("serverUrl")
            ?: return null
        if (!UrlPolicy.isAllowedHttpUrl(url)) return null
        return ParsedPairingConfig(
            name = obj.optNullableString("name") ?: hostLabel(url),
            serverUrl = url.trimEnd('/'),
            accessToken = obj.optCleanString("token").ifEmpty {
                obj.optCleanString("access_token").ifEmpty { obj.optCleanString("accessToken") }
            },
            quicAddr = obj.optNullableString("quic_addr") ?: obj.optNullableString("quicAddr") ?: obj.optNullableString("quic"),
            certFingerprintSha256 = obj.optNullableString("cert_fingerprint_sha256") ?: obj.optNullableString("fp")
        )
    }

    private fun parseQueryParams(raw: String?): Map<String, String> {
        if (raw.isNullOrBlank()) return emptyMap()
        val out = LinkedHashMap<String, String>()
        for (pair in raw.split('&')) {
            if (pair.isBlank()) continue
            val idx = pair.indexOf('=')
            val k = decode(if (idx >= 0) pair.substring(0, idx) else pair)
            val v = if (idx >= 0) decode(pair.substring(idx + 1)) else ""
            if (k.isNotEmpty()) out[k] = v
        }
        return out
    }

    private fun decode(s: String): String = try {
        URLDecoder.decode(s, "UTF-8")
    } catch (_: Throwable) {
        s
    }

    private fun hostLabel(url: String): String = try {
        val u = URI(url)
        if (u.port > 0) "${u.host}:${u.port}" else (u.host ?: "Hub")
    } catch (_: Throwable) {
        "Hub"
    }
}
