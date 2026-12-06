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

    func webView(_ webView: WKWebView, start urlSchemeTask: any WKURLSchemeTask) {
        guard let reqUrl = urlSchemeTask.request.url else {
            urlSchemeTask.didFailWithError(URLError(.badURL))
            return
        }

        let targetUrl: URL?
        if schemeKind == "media" {
            let host = reqUrl.host ?? ""
            let path = reqUrl.path
            targetUrl = URL(string: "http://127.0.0.1:\(bridgePort)/__bridge/media/\(host)\(path)")
        } else {
            // agentsdock-canvas://canvas/<profileId>/<generation>/<sessionId>/<name>/<theme>
            let comps = reqUrl.pathComponents.filter { $0 != "/" }
            if comps.count >= 4 {
                let profileId = comps[0]
                let sessionId = comps[2]
                let name = comps[3]
                let theme = comps.count >= 5 ? comps[4] : "dark"
                targetUrl = URL(
                    string: "http://127.0.0.1:\(bridgePort)/__bridge/canvas/\(profileId)/\(sessionId)/\(name)?theme=\(theme)"
                )
            } else {
                targetUrl = nil
            }
        }

        guard let target = targetUrl else {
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
