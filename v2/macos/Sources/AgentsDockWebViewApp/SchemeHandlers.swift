import Foundation
@preconcurrency import WebKit

/// Handles `agentsdock-media://` and `agentsdock-canvas://` requests inside `WKWebView` by
/// proxying them over the authenticated local Rust bridge (`127.0.0.1:<port>`), keeping Hub
/// credentials out of the renderer while preserving HTTP 206 Range streaming and CSP isolation.
@MainActor
final class AgentsDockSchemeHandler: NSObject, WKURLSchemeHandler {
    private let bridgePort: UInt16
    private let bridgeToken: String
    private let schemeKind: String // "media" or "canvas"
    private let session: URLSession
    private var activeTasks: [ObjectIdentifier: URLSessionDataTask] = [:]

    init(bridgePort: UInt16, bridgeToken: String, schemeKind: String) {
        self.bridgePort = bridgePort
        self.bridgeToken = bridgeToken
        self.schemeKind = schemeKind
        let cfg = URLSessionConfiguration.ephemeral
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        self.session = URLSession(configuration: cfg)
        super.init()
    }

    static func rewriteTargetURL(for reqUrl: URL, schemeKind: String, bridgePort: UInt16) -> URL? {
        guard let reqComponents = URLComponents(url: reqUrl, resolvingAgainstBaseURL: false) else {
            return nil
        }

        if schemeKind == "media" {
            guard let encodedHost = reqComponents.percentEncodedHost, !encodedHost.isEmpty else {
                return nil
            }
            let encodedPath = reqComponents.percentEncodedPath
            var out = URLComponents()
            out.scheme = "http"
            out.host = "127.0.0.1"
            out.port = Int(bridgePort)
            out.percentEncodedPath = "/__bridge/media/\(encodedHost)\(encodedPath)"
            if let encodedQuery = reqComponents.percentEncodedQuery, !encodedQuery.isEmpty {
                out.percentEncodedQuery = encodedQuery
            }
            return out.url
        } else {
            // agentsdock-canvas://canvas/<profileId>/<generation>/<sessionId>/<name>/index.html?theme=<json>
            let encodedComps = reqComponents.percentEncodedPath
                .split(separator: "/", omittingEmptySubsequences: true)
                .map(String.init)
            guard encodedComps.count >= 4 else {
                return nil
            }
            let encodedProfileId = encodedComps[0]
            let encodedSessionId = encodedComps[2]
            let encodedName = encodedComps[3]
            let decodedTheme: String? = reqComponents.percentEncodedQueryItems?
                .first(where: { $0.name == "theme" })?
                .value
                .flatMap { $0.replacingOccurrences(of: "+", with: "%20").removingPercentEncoding }
                ?? reqComponents.queryItems?.first(where: { $0.name == "theme" })?.value
            let theme = (decodedTheme?.isEmpty == false) ? decodedTheme! : "dark"
            let encodedTheme = percentEncodeQueryValue(theme)

            var out = URLComponents()
            out.scheme = "http"
            out.host = "127.0.0.1"
            out.port = Int(bridgePort)
            out.percentEncodedPath = "/__bridge/canvas/\(encodedProfileId)/\(encodedSessionId)/\(encodedName)"
            out.percentEncodedQuery = "theme=\(encodedTheme)"
            return out.url
        }
    }

    static func percentEncodeQueryValue(_ value: String) -> String {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? value
    }

    func webView(_ webView: WKWebView, start urlSchemeTask: any WKURLSchemeTask) {
        guard let reqUrl = urlSchemeTask.request.url else {
            urlSchemeTask.didFailWithError(URLError(.badURL))
            return
        }

        guard let target = Self.rewriteTargetURL(for: reqUrl, schemeKind: schemeKind, bridgePort: bridgePort) else {
            urlSchemeTask.didFailWithError(URLError(.badURL))
            return
        }

        var proxyReq = URLRequest(url: target)
        proxyReq.httpMethod = urlSchemeTask.request.httpMethod ?? "GET"
        proxyReq.setValue(bridgeToken, forHTTPHeaderField: "X-AgentsDock-Bridge-Token")
        if let range = urlSchemeTask.request.value(forHTTPHeaderField: "Range") {
            proxyReq.setValue(range, forHTTPHeaderField: "Range")
        }

        let taskKey = ObjectIdentifier(urlSchemeTask as AnyObject)
        nonisolated(unsafe) let schemeTask = urlSchemeTask
        let dataTask = session.dataTask(with: proxyReq) { [weak self] data, response, error in
            DispatchQueue.main.async { [weak self] in
                guard let self, self.activeTasks.removeValue(forKey: taskKey) != nil else { return }

                if let error {
                    schemeTask.didFailWithError(error)
                    return
                }
                guard let httpResp = response as? HTTPURLResponse else {
                    schemeTask.didFailWithError(URLError(.badServerResponse))
                    return
                }
                var headers: [String: String] = [:]
                for (k, v) in httpResp.allHeaderFields {
                    if let ks = k as? String, let vs = v as? String {
                        headers[ks] = vs
                    }
                }
                let outResp = HTTPURLResponse(
                    url: reqUrl,
                    statusCode: httpResp.statusCode,
                    httpVersion: "HTTP/1.1",
                    headerFields: headers
                ) ?? URLResponse(
                    url: reqUrl,
                    mimeType: httpResp.mimeType,
                    expectedContentLength: data?.count ?? 0,
                    textEncodingName: httpResp.textEncodingName
                )
                schemeTask.didReceive(outResp)
                if let data {
                    schemeTask.didReceive(data)
                }
                schemeTask.didFinish()
            }
        }

        activeTasks[taskKey] = dataTask
        dataTask.resume()
    }

    func webView(_ webView: WKWebView, stop urlSchemeTask: any WKURLSchemeTask) {
        let taskKey = ObjectIdentifier(urlSchemeTask as AnyObject)
        activeTasks.removeValue(forKey: taskKey)?.cancel()
    }
}
