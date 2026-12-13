import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { buildHtmlPage, htmlPageNamesExternalResources } from './html-page'

const policyOf = (page: string) => /<meta http-equiv="Content-Security-Policy" content="([^"]*)">/.exec(page)?.[1]

const shellPolicy = policyOf(readFileSync('../server/canvas_runtime/shell.html', 'utf8')) ?? ''
assert.ok(shellPolicy.includes('script-src data:'), 'the Canvas shell states its policy')
assert.equal(
  policyOf(buildHtmlPage('')),
  shellPolicy
    .replace('script-src data:', "script-src 'unsafe-inline'")
    .replace('img-src data: blob:;', 'img-src data: blob:; media-src data: blob:;'),
  'an HTML file gets the Canvas policy, with inline script and embedded data:/blob: media allowed',
)

const meta = buildHtmlPage('')
assert.equal(buildHtmlPage('<!DOCTYPE html>\n<html lang="en"><body>Hi</body></html>'), `<!DOCTYPE html>${meta}\n<html lang="en"><body>Hi</body></html>`, 'the policy follows the doctype, so the page stays in standards mode')
assert.equal(buildHtmlPage('\n  <!doctype html><p>x'), `\n  <!doctype html>${meta}<p>x`, 'whitespace before the doctype is kept')
assert.equal(buildHtmlPage('<p>fragment</p>'), `${meta}<p>fragment</p>`, 'a file without a doctype gets the policy first')
assert.equal(buildHtmlPage('<script>var s = "<!doctype html>"</script>'), `${meta}<script>var s = "<!doctype html>"</script>`, 'only a leading doctype counts')
assert.equal(buildHtmlPage('\uFEFF<!doctype html><p>x'), `<!doctype html>${meta}<p>x`, 'a byte order mark is dropped and the page stays in standards mode')
// After each of these the HTML parser has opened <body>; a policy behind them would be ignored.
for (const lead of ['\u00A0', '\u000B', '\u3000', '\u2028', ' \uFEFF']) {
  assert.equal(buildHtmlPage(`${lead}<!doctype html><script>fetch("https://example.com")</script>`), `${meta}${lead}<!doctype html><script>fetch("https://example.com")</script>`, `the policy comes first when ${JSON.stringify(lead)} precedes the doctype`)
}
assert.equal(buildHtmlPage('\uFEFF\uFEFF<!doctype html>'), `${meta}\uFEFF<!doctype html>`, 'a second byte order mark is content, so the policy comes first')

for (const [html, expected, message] of [
  ['<script src="https://cdn.example.com/chart.js"></script>', true, 'a script from a CDN'],
  ['<link rel="stylesheet" href="style.css">', true, 'a stylesheet beside the file'],
  ['<img alt="" src=photo.png>', true, 'an unquoted image path'],
  ['<video poster="cover.jpg" controls></video>', true, 'a video poster'],
  ['<style>@import url("https://fonts.example.com/inter.css");</style>', true, 'a CSS import'],
  ['<div style="background: url(//cdn.example.com/bg.png)"></div>', true, 'a CSS url() on the network'],
  ['<style>.hero { background: url(bg.png) } @font-face { src: url(\'inter.woff2\') }</style>', true, 'a CSS url() beside the file'],
  ['<div style="background: url(data:image/png;base64,AAAA)"></div><style>.a { mask: url("blob:x") }</style>', false, 'an embedded CSS image'],
  ['<a href="https://example.com/docs">Docs</a>', false, 'a link is not a resource'],
  ['<img src="data:image/png;base64,AAAA"><img src="">', false, 'an embedded image and an empty src'],
  ['<svg><rect fill="url(#fade)"/><use href="#mark"/></svg>', false, 'references inside the file'],
  ['<script>const next = new URL("https://example.com/next"); if (a < b) show(next)</script>', false, 'a URL a script builds'],
  ['<pre>&lt;script src="https://cdn.example.com/x.js"&gt;</pre>', false, 'markup shown as text'],
] as const) assert.equal(htmlPageNamesExternalResources(html), expected, message)

// A report with a library embedded: 200 KB of comparisons took 7 s when a tag was allowed to run across `<`.
const embeddedScript = `<script>${'if(a<b && c<d) f(x); '.repeat(10000)}</script>`
const scanStarted = performance.now()
assert.equal(htmlPageNamesExternalResources(embeddedScript), false, 'comparisons in a script are not tags')
assert.ok(performance.now() - scanStarted < 1000, 'the scan of an embedded script stays linear')

console.log('HTML file page regressions passed')
