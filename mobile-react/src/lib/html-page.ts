/**
 * The page an HTML file renders as in the file viewer: the file's own markup
 * under the policy of the Canvas shell (server/canvas_runtime/shell.html),
 * with inline script where the shell allows `data:` script. The page runs its
 * script and loads nothing over the network.
 * Pure: no React Native imports, so it runs under node for tests.
 */

export const HTML_PAGE_BASE_URL = 'about:blank'

const HTML_PAGE_POLICY = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; media-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"

export function buildHtmlPage(html: string): string {
  // load-bearing: only what the HTML parser skips before a doctype may stay in front of the policy, which is one
  // byte order mark and ASCII whitespace. After any other character, a no-break space for one, the parser has
  // opened <body>, and a policy <meta> outside <head> is ignored: the page would run without a policy.
  const markup = html.startsWith('\uFEFF') ? html.slice(1) : html
  // After the doctype: a tag in front of it would put the page in quirks mode.
  const doctype = /^[ \t\n\f\r]*<!doctype[^>]*>/i.exec(markup)?.[0] ?? ''
  return `${doctype}<meta http-equiv="Content-Security-Policy" content="${HTML_PAGE_POLICY}">${markup.slice(doctype.length)}`
}

/**
 * Whether the markup names a resource the policy refuses: a `src`, `srcset`,
 * `poster`, `<link href>`, CSS `url()` or `@import` that is not embedded in
 * the file as `data:` or `blob:`. Requests a script makes while it runs are
 * refused too, but are not visible here.
 */
export function htmlPageNamesExternalResources(html: string): boolean {
  // `[^<>]*`, not `[^>]*`: a tag ends at the next `<` too. Without that, the `a<b` comparisons of an embedded
  // script each start a scan to the end of the script, which took seconds on a 200 KB file.
  return /<[a-z][^<>]*\s(?:src|srcset|poster)\s*=\s*["']?(?!data:|blob:)[^"'\s>]|<link\b[^<>]*\shref\s*=\s*["']?(?!data:)[^"'\s>]/i.test(html)
    // Case-sensitive: `new URL('https://…')` in a script is not a stylesheet reference.
    || /@import\b|\burl\(\s*["']?(?!data:|blob:|#)[^"')\s]/.test(html)
}
