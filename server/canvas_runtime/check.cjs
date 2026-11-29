/* The part of `agentsdock_canvas.py check` that compiling cannot do: the Canvas's code is run once outside
 * the app, with the scripts the app loads, so that what leaves the reader with an error or a broken formula
 * is reported before the link is handed over. compile.cjs --check calls check().
 *
 * An error is only what is a defect for the reader in the app as well: an exception thrown by the Canvas or
 * the SDK while rendering, code that does not end, a formula KaTeX rejects, a formula whose backslash a
 * JavaScript string took. The check runs for every agent on every Canvas, so a doubt is a warning (a formula
 * in text that nothing typesets can be meant as source) or is left out, and what needs the real page
 * (effects, the charts' drawing, timers) is not run.
 *
 * What only the page has (a property of window, document, navigator, location or performance without a
 * stand-in here) reads as undefined. An exception after such a read is settled by a second run in which the
 * read gives a value: thrown again on the same line it is the Canvas's own and an error; gone, it came from
 * the missing value and is a note with its text. An exception on a path that only the missing value leads to
 * therefore ends as a note.
 *
 * Two processes. check() runs in the compiler's process; the Canvas's code runs in a child (this file as its
 * main script) with a short environment, a heap limit, a time limit and, where this Node has them, the
 * permission flags that deny file writes, child processes and workers. This guards against an honest mistake
 * (an endless loop, a runaway allocation, a handler that reaches for the system); it is not a boundary
 * against a hostile file, which can still forge its own report or use the network.
 *
 * Why not the runtime's own React: the bundle holds React's renderer for a document and no server renderer,
 * and Node has no document. A document implementation would be a dependency larger than the rest of this
 * directory, and effects and the charting library would then run against a page without layout: another
 * source of false errors. A Canvas can import five of React's hooks and the SDK's three, and no class,
 * context or Suspense, so the part of React to reproduce is small: a walk over the element tree that calls
 * each function component. Where the walk differs from React, the difference must not become an error: what
 * the walk refuses through its own handling of state and hooks (Refused) is a warning, what it cannot render
 * (Unchecked) is a note, and an exception raised by the check's own code is a note. Known differences: effects, layout effects and refs to
 * elements never run; a handler's state changes apply at once (no batching) and the next state is rendered
 * after the handler and its promise callbacks ended; memo, forwardRef, lazy, context, Suspense and class
 * components are not rendered (the SDK uses none outside its charts); keys only place a component's state
 * and duplicate keys are not noticed; elements are not validated (void elements, style); the events are a
 * click (with the elements around it), a select's change and a checkbox or radio: no capture phase and no
 * key, pointer or hover events.
 *
 * Formulas are the ones the renderer itself hands to KaTeX, read where it calls it, so a dollar sign it
 * shows as text is never taken for one.
 */
'use strict';
const fs = require('node:fs');
const path = require('node:path');

const MAP_COMMENT = '\n//# sourceMappingURL=data:application/json;base64,';
// Private-use characters put before a backslash the check restores: the renderer treats them as text.
const RESTORED = '\uE000';
const RESTORED_LINE_BREAK = '\uE001';
const MARKS = /[\uE000\uE001]/g;
const CONTROL_ESCAPES = { '\t': 't', '\f': 'f', '\b': 'b', '\v': 'v', '\r': 'r' };
const ESCAPES = { t: '\t', f: '\f', b: '\b', v: '\v', r: '\r', n: '\n', 0: '\0' };
// States after the first are rendered until this much time has passed: check runs after every edit.
const EXPLORE_MS = 2000;
// One load, render or handler of the Canvas, promise callbacks included. An endless loop uses the processor
// for all of it; on a host too busy to give the check that much, the limit says nothing about the Canvas.
const RUN_MS = 10000;
// The whole child: what RUN_MS cannot interrupt.
const CHILD_MS = 60000;
const HEAP_MB = 1024;
// A control that leads to a new state each time it is used (a counter) is followed this many times.
const CHAIN = 40;
// Levels of elements the walk follows; each takes several frames of the JavaScript stack.
const DEPTH = 250;
// React's own limit for a component that sets its state while rendering.
const RE_RENDERS = 25;

const shorten = text => { const flat = String(text).replace(/\s+/g, ' ').trim(); return flat.length > 90 ? flat.slice(0, 87) + '...' : flat; };

// The string and template literals in which JavaScript changed a backslash: before a letter (\n is a line
// break there and the backslash of \alpha is dropped; \t, \f, \b, \v, \r leave a control character, which
// the rendered text shows by itself) and before punctuation (\{, \|, \%, \, give the bare character). Each
// entry: the text as the program gets it, the same text with those backslashes back, marked, and the line
// of each. Raw templates (String.raw, tex) and JSX attribute strings keep theirs.
function changedLiterals(source) {
  const ts = require('./typescript/typescript.js');
  const file = ts.createSourceFile('artifact.canvas.tsx', source, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TSX);
  const found = [];
  function literal(node, raw) {
    let restored = '';
    const lines = [];
    let dollarOnLine = false;
    const mark = (kind, at) => { restored += kind + '\\'; lines.push(file.getLineAndCharacterOfPosition(node.getStart()).line + 1 + raw.slice(0, at).split('\n').length - 1); };
    for (let i = 0; i < raw.length; i++) {
      const ch = raw[i];
      if (ch !== '\\') {
        restored += ch;
        dollarOnLine = ch === '$' || (dollarOnLine && ch !== '\n');
        continue;
      }
      const next = raw[++i] || '';
      let hex;
      if (next === 'n' && /[A-Za-z]/.test(raw[i + 1] || '')) {
        // Only where a formula could span it: a dollar sign on the line before and on the line after.
        if (dollarOnLine && /^[^\n\\]*(?:\\[^n][^\n\\]*)*/.exec(raw.slice(i + 1))[0].includes('$')) { mark(RESTORED_LINE_BREAK, i); restored += 'n'; }
        else { restored += '\n'; dollarOnLine = false; }
      } else if (next === 'x' && (hex = /^[0-9A-Fa-f]{2}/.exec(raw.slice(i + 1)))) { restored += String.fromCharCode(parseInt(hex[0], 16)); i += 2; }
      else if (next === 'u' && (hex = /^(?:\{([0-9A-Fa-f]+)\}|([0-9A-Fa-f]{4}))/.exec(raw.slice(i + 1)))) { restored += String.fromCodePoint(parseInt(hex[1] || hex[2], 16)); i += hex[0].length; }
      else if (next === '\r' || next === '\n') { if (next === '\r' && raw[i + 1] === '\n') i++; }
      else if (next in ESCAPES) restored += ESCAPES[next];
      // A backslash that is itself escaped, a quote and a dollar sign are written that way on purpose.
      else if (/[A-Za-z]/.test(next) || /[ !#%&()*+,\-./:;<=>?@[\]^_{|}~]/.test(next)) { mark(RESTORED, i); restored += next; }
      else restored += next;
    }
    // The check's own reading of the escapes must give the text TypeScript gives, or the literal is left alone.
    if (lines.length && node.text.includes('$') && restored.replace(/\uE001\\n/g, '\n').replace(/\uE000\\/g, '') === node.text) found.push({ text: node.text, restored, lines });
  }
  (function visit(node) {
    if (ts.isTaggedTemplateExpression(node)) {
      visit(node.tag);
      if (ts.isTemplateExpression(node.template)) node.template.templateSpans.forEach(span => visit(span.expression));
      return;
    }
    if (ts.isStringLiteral(node)) { if (!ts.isJsxAttribute(node.parent) && node.text.length > 2) literal(node, source.slice(node.getStart() + 1, node.end - 1)); }
    else if (node.rawText !== undefined && node.text.length > 2) literal(node, node.rawText);
    ts.forEachChild(node, visit);
  })(file);
  return found;
}

// In the compiler's process: runs the Canvas in a child and returns its report.
function check(source, bundle, parts) {
  const mapAt = bundle.lastIndexOf(MAP_COMMENT);
  const javascript = bundle.slice(0, mapAt + 1);
  const report = { javascript_bytes: Buffer.byteLength(javascript), findings: [], notes: [], states: 0, controls: 0, unfollowed: 0 };
  // load-bearing: a fault of the check itself must not fail a Canvas that compiled.
  try {
    const payload = { source, javascript, map: bundle.slice(mapAt + MAP_COMMENT.length), parts, literals: source.includes('\\') ? changedLiterals(source) : [] };
    // Nothing of the agent's environment, which can hold tokens. Only what a node binary may need to start
    // (the directories of its shared libraries, its ICU data) and what dates and numbers are formatted by:
    // each is a zone, a locale or a list of directories, none a place for a credential.
    const env = {};
    for (const name of ['TZ', 'LANG', 'LC_ALL', 'LD_LIBRARY_PATH', 'DYLD_LIBRARY_PATH', 'DYLD_FALLBACK_LIBRARY_PATH', 'NODE_ICU_DATA']) if (process.env[name]) env[name] = process.env[name];
    const permission = ['--permission', '--experimental-permission'].find(flag => process.allowedNodeEnvironmentFlags.has(flag));
    function render(flags, present) {
      const child = require('node:child_process').spawnSync(process.execPath, ['--max-old-space-size=' + HEAP_MB, ...flags, __filename],
        { input: JSON.stringify({ ...payload, present }), env, timeout: CHILD_MS, killSignal: 'SIGKILL', maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' });
      const said = String(child.stdout || '').split('\n').map(line => { try { return JSON.parse(line); } catch (error) { return null; } }).filter(Boolean);
      return { child, said, done: said.find(line => line.report), phase: (said.filter(line => line.phase).pop() || {}).phase };
    }
    let flags = permission ? [permission, '--allow-fs-read=' + __dirname] : [];
    let outcome = render(flags, false);
    // A child that did not get as far as the Canvas's code failed for a reason of the host; once more without the flags.
    if (!outcome.done && !outcome.phase && permission) outcome = render(flags = [], false);
    if (outcome.done) {
      const { doubts, thrown, ...rendered } = outcome.done.report;
      // An exception after the Canvas read something only the page has may come from its absence. A second run,
      // in which such a read gives a value, settles it: thrown again on the same line, it is the Canvas's own.
      const again = doubts.length ? render(flags, true).done : null;
      for (const doubt of doubts) {
        if (again && again.report.thrown.includes(doubt.thrown)) rendered.findings.push({ level: 'error', rule: 'render', place: doubt.place, message: doubt.error });
        else rendered.notes.push(doubt.note);
      }
      // The first run may have stopped at the doubt (while the module loads, nothing is rendered): what the
      // second found in the text it rendered counts as well. Its exceptions do not: the stand-in may cause them.
      for (const finding of again ? again.report.findings : []) {
        if (finding.rule !== 'render' && !rendered.findings.some(known => known.rule === finding.rule && known.message === finding.message)) rendered.findings.push(finding);
      }
      return Object.assign(report, rendered);
    }
    const { child, phase } = outcome;
    const why = child.error && child.error.code === 'ETIMEDOUT' ? 'did not end within ' + CHILD_MS / 1000 + ' s' : 'ended without a result (' + (child.signal || 'status ' + child.status) + ')';
    // load-bearing: before the Canvas's code ran, the fault is the check's or the host's and must not fail the
    // Canvas; after it, a child without a complete report is never a pass.
    if (!phase) report.notes.push('not rendered: the check could not start its render (' + shorten(String(child.error || child.stderr || child.status).split('\n')[0]) + ')');
    else report.findings.push({ level: 'error', rule: 'render', place: phase, message: 'running the Canvas ' + why + ': it uses more time or memory than a page has, or ended the process' });
  } catch (error) { report.notes.push('not rendered: the check failed (' + shorten(error && error.message) + ')'); }
  return report;
}

// What the page has that a bare JavaScript context lacks, as far as it can be given faithfully. Anything else
// a Canvas reads from these objects is told to __missing.
const PAGE = `
(function () {
  var noop = function () {};
  // Stands for a value only the page has, in the run that asks whether an exception came from its absence:
  // it can be called, constructed, iterated and used as a number, and each of its properties is the same thing.
  var anything = new Proxy(function () {}, {
    get: function (target, name) {
      if (name === Symbol.toPrimitive) return function () { return 0; };
      if (name === Symbol.iterator) return function () { return [][Symbol.iterator](); };
      return name === 'then' ? undefined : anything;
    },
    apply: function () { return anything; },
    construct: function () { return anything; },
  });
  function rest(owner, target) {
    return new Proxy(target, { get: function (object, name) {
      if (name in object || typeof name === 'symbol') return object[name];
      return __missing(owner + '.' + name) ? anything : undefined;
    } });
  }
  function element() {
    return rest('element', { style: { setProperty: noop, removeProperty: noop }, classList: { add: noop, remove: noop, toggle: noop },
      setAttribute: noop, removeAttribute: noop, addEventListener: noop, removeEventListener: noop, appendChild: noop, removeChild: noop,
      clientWidth: 1280, clientHeight: 800 });
  }
  function Observer() {}
  Observer.prototype.observe = Observer.prototype.unobserve = Observer.prototype.disconnect = noop;
  Observer.prototype.takeRecords = function () { return []; };
  globalThis.ResizeObserver = globalThis.IntersectionObserver = globalThis.MutationObserver = Observer;
  globalThis.window = globalThis.self = rest('window', globalThis);
  var url = 'agentsdock-canvas://check/';
  globalThis.location = rest('location', { href: url, protocol: 'agentsdock-canvas:', host: 'check', hostname: 'check', port: '', pathname: '/', search: '', hash: '', origin: 'null',
    toString: function () { return url; }, assign: noop, replace: noop, reload: noop });
  globalThis.document = rest('document', { documentElement: element(), body: element(), head: element(), createElement: element,
    getElementById: function () { return null; }, querySelector: function () { return null; }, querySelectorAll: function () { return []; },
    addEventListener: noop, removeEventListener: noop, compatMode: 'CSS1Compat', visibilityState: 'visible', hidden: false,
    baseURI: url, URL: url, documentURI: url, location: globalThis.location, defaultView: globalThis.window, title: '', referrer: '', readyState: 'complete', characterSet: 'UTF-8' });
  globalThis.navigator = rest('navigator', { userAgent: 'AgentsDock Canvas check', language: 'en-US', languages: ['en-US'], onLine: true,
    platform: 'MacIntel', vendor: '', hardwareConcurrency: 8, maxTouchPoints: 0, cookieEnabled: true,
    clipboard: { writeText: function () { return Promise.resolve(); }, readText: function () { return Promise.resolve(''); } } });
  globalThis.performance = rest('performance', globalThis.performance);
  globalThis.screen = { width: 1280, height: 800, availWidth: 1280, availHeight: 800, colorDepth: 24, pixelDepth: 24 };
  globalThis.visualViewport = { width: 1280, height: 800, scale: 1, offsetLeft: 0, offsetTop: 0, pageLeft: 0, pageTop: 0, addEventListener: noop, removeEventListener: noop };
  globalThis.outerWidth = 1280; globalThis.outerHeight = 800;
  globalThis.console = new Proxy({}, { get: function () { return noop; } });
  // Nothing scheduled runs: the check ends with the first render of each state.
  globalThis.setTimeout = globalThis.setInterval = globalThis.requestAnimationFrame = function () { return 0; };
  globalThis.clearTimeout = globalThis.clearInterval = globalThis.cancelAnimationFrame = noop;
  globalThis.queueMicrotask = function (callback) { Promise.resolve().then(callback); };
  // The page's policy allows no connection.
  globalThis.fetch = function () { return Promise.reject(new TypeError('Failed to fetch')); };
  globalThis.addEventListener = globalThis.removeEventListener = globalThis.scrollTo = noop;
  globalThis.innerWidth = 1280; globalThis.innerHeight = 800; globalThis.devicePixelRatio = 2; globalThis.scrollX = globalThis.scrollY = 0;
  globalThis.matchMedia = function (query) { return { matches: false, media: query, addEventListener: noop, removeEventListener: noop, addListener: noop, removeListener: noop }; };
  globalThis.webkit = { messageHandlers: { zedCanvas: { postMessage: function (message) { __post(message); } } } };
})();
`;

// What the walk cannot render: the check gives no verdict on it.
class Unchecked extends Error {}
// What React refuses and the walk reproduces only through its own handling of state and hooks (a state set in
// every render, a hook behind a condition): a warning, because the walk may differ from React there.
class Refused extends Error {}
// What React refuses whatever the state is (an object as a child, a component that is undefined): reported
// like an exception of the Canvas, with React's text.
class Invalid extends Error {}

// Source line (1-based) of each mapping of the bundle's source map: [generated column, source index, source line].
function decodeMappings(mappings) {
  const digits = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  let sourceIndex = 0;
  let sourceLine = 0;
  return mappings.split(';').map(line => {
    let column = 0;
    return line.split(',').filter(Boolean).map(segment => {
      const fields = [];
      let value = 0;
      let shift = 0;
      for (const ch of segment) {
        const digit = digits.indexOf(ch);
        value += (digit & 31) << shift;
        if (digit & 32) { shift += 5; continue; }
        fields.push(value & 1 ? -(value >> 1) : value >> 1);
        value = shift = 0;
      }
      column += fields[0];
      if (fields.length > 1) { sourceIndex += fields[1]; sourceLine += fields[2]; }
      return [column, sourceIndex, sourceLine + 1];
    });
  });
}

// In the child: loads the scripts of the page and the Canvas, renders its states and fills the report.
function render({ source, javascript, map, parts, literals, present }, result, say) {
  const vm = require('node:vm');
  const { findings, notes } = result;
  const reported = new Set();
  function report(level, rule, place, message) {
    if (reported.has(rule + message)) return;
    reported.add(rule + message);
    findings.push({ level, rule, place, message });
  }
  function note(text) { if (!notes.includes(text)) notes.push(text); }
  const sourceMap = JSON.parse(Buffer.from(map, 'base64').toString('utf8'));
  const mappings = decodeMappings(sourceMap.mappings);
  // The first frame of the stack inside the Canvas: for an error thrown by the SDK, the call that led to it.
  function lineOfError(error) {
    const frame = /canvas\.js:(\d+):(\d+)/.exec(String(error && error.stack));
    if (!frame) return '';
    let found;
    for (const segment of mappings[frame[1] - 1] || []) { if (segment[0] > frame[2] - 1) break; found = segment; }
    return found && /artifact\.canvas\.tsx$/.test(sourceMap.sources[found[1]]) ? 'L' + found[2] : '';
  }
  // A formula's line: where the source holds it between dollar signs, or its text alone, as written once or
  // with doubled backslashes.
  function lineOfText(text) {
    let at = -1;
    for (const written of [text, text.replace(/\\/g, '\\\\')]) {
      if (at < 0) at = source.indexOf('$' + written + '$');
      if (at < 0 && written.length > 3) at = source.indexOf(written);
    }
    return at < 0 ? '' : 'L' + source.slice(0, at).split('\n').length;
  }

  // ---- the scripts the app loads, in a context of their own
  let canvasState = {};
  const trail = [];       // components being rendered, outermost first
  const missing = new Set();  // what the Canvas read that only the page has
  let tracking = false;   // off while the page's own scripts load
  const context = vm.createContext({
    __post(message) {
      const posted = JSON.parse(message);
      if (posted.kind === 'state') canvasState = { ...canvasState, [posted.key]: posted.value };
    },
    __missing(name) { if (tracking) missing.add(name); return tracking && present; },
    // What Node and every WebView have alike.
    structuredClone, URL, URLSearchParams, TextEncoder, TextDecoder, atob, btoa, AbortController, crypto: globalThis.crypto,
    performance: { now: () => performance.now(), timeOrigin: performance.timeOrigin, mark() {}, measure() {} },
  // Promise callbacks of the Canvas run at the end of each call into the context, inside its time limit.
  }, { microtaskMode: 'afterEvaluate' });
  vm.runInContext(PAGE, context);
  for (const name of parts) vm.runInContext(fs.readFileSync(path.join(__dirname, name), 'utf8'), context, { filename: name });
  const React = context.__zedCanvasModules.react;
  const sdk = context.__zedCanvasModules['@zed/canvas'];
  const host = context.__zedCanvasHost;
  const internals = React.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE;
  if (!internals || !host) { note('not rendered: this runtime bundle has no hook dispatcher the check can set'); return; }
  // As the app's mount does: the theme a component reads through useHostTheme, and no saved state.
  host.updateTheme({ background: '#202124', foreground: '#e8eaed', muted: '#9aa0a6', border: '#45484d', accent: '#8ab4f8', kind: 'dark' });
  const ELEMENT = React.createElement('div').$$typeof;
  const FRAGMENT = React.Fragment;
  const FormulaText = sdk.tex({ raw: [''] }).type;
  const charts = new Set([sdk.BarChart, sdk.LineChart, sdk.PieChart]);
  const names = new Map(Object.entries(sdk).filter(entry => typeof entry[1] === 'function').map(entry => [entry[1], entry[0]]));
  // Components whose text props are typed string in sdk.d.ts: a tex value does not compile there.
  const stringOnly = new Set([sdk.Select, sdk.Checkbox, sdk.Toggle, sdk.TodoList, sdk.TextInput, sdk.TextArea, sdk.UsageBar]);
  // Elements whose text is meant to be read as source.
  const SOURCE = new Set(['code', 'pre', 'kbd', 'samp', 'style', 'script', 'textarea']);

  // ---- formulas: every call the renderer makes to KaTeX
  const formulas = new Map();   // TeX of the page as written -> KaTeX's reason when it rejects it
  let probe = null;             // while a text is rendered apart from the page: the formulas handed to KaTeX in it
  const typeset = context.katex.renderToString;
  const typesetBefore = new Map();
  context.katex.renderToString = function (tex, options) {
    const plain = tex.replace(MARKS, '');
    const key = (options.displayMode ? 'D' : 'I') + plain;
    let outcome = typesetBefore.get(key);
    if (!outcome) {
      try { outcome = { markup: typeset(plain, options) }; } catch (error) { outcome = { error }; }
      typesetBefore.set(key, outcome);
    }
    if (probe) probe.push({ tex, display: options.displayMode, reason: outcome.error ? outcome.error.message : null });
    else formulas.set(tex, outcome.error ? outcome.error.message : null);
    if (outcome.error) throw outcome.error;
    return outcome.markup;
  };
  const commands = new Map();
  function isCommand(name) {
    if (!commands.has(name)) {
      let known = true;
      try { typeset('\\' + name, { output: 'mathml', throwOnError: true }); } catch (error) { known = !/Undefined control sequence/.test(error.message); }
      commands.set(name, known);
    }
    return commands.get(name);
  }
  const hasCommand = text => (text.match(/\\[A-Za-z]+/g) || []).some(command => isCommand(command.slice(1)));

  // ---- rendering
  const instances = new Map();  // path of a component in the tree -> { type, cells }: its hook state across renders
  const sources = new Map();    // Markdown and tex sources as the components got them -> the component
  const plain = new Map();      // text outside Markdown and tex that holds a dollar sign and a backslash -> labelOf then
  const loose = new Set();      // text after a dollar sign that Markdown or tex shows as text, with a TeX command
  const clicks = [];            // onClick handlers of the elements around the one being rendered
  let frame = null;
  let depth = 0;
  let actions = null;           // controls of the state being rendered; null where the reader cannot use them
  let mounted = null;           // component slots visited in the current renderState walk; unvisited slots unmount
  let text = 'plain';           // what a string being rendered is: 'plain', 'prose' (Markdown or tex output), or null (source)
  let labelOf = '';             // the SDK component being rendered whose text is typed string, so that no tex fits there
  let when = 'while the module loads';
  const within = () => trail.length ? 'in ' + trail.slice(-6).reverse().join(' < ') + (trail.length > 6 ? ' < ...' : '') : '';
  const place = error => [lineOfError(error), within(), when].filter(Boolean).join(', ');

  function cell(kind, create) {
    const index = frame.index++;
    if (!(index in frame.cells)) frame.cells[index] = Object.assign({ kind }, create());
    else if (frame.cells[index].kind !== kind) throw new Refused('React: this component calls its hooks in another order than in its previous render');
    return frame.cells[index];
  }
  const changed = (before, after) => !before || !after || before.length !== after.length || after.some((value, index) => !Object.is(value, before[index]));
  const dispatcher = new Proxy({
    useState(initial) {
      const cells = frame.cells;
      const state = cell('state', () => ({ value: typeof initial === 'function' ? initial() : initial }));
      state.set = state.set || (next => {
        const before = state.value;
        state.value = typeof next === 'function' ? next(before) : next;
        // Set while its own component renders: React discards that pass and renders the component again.
        if (frame && frame.cells === cells && !Object.is(before, state.value)) frame.again = true;
      });
      return [state.value, state.set];
    },
    useRef: initial => cell('ref', () => ({ value: { current: initial } })).value,
    useMemo(create, deps) {
      const memo = cell('memo', () => ({}));
      if (changed(memo.deps, deps)) { memo.value = create(); memo.deps = deps; }
      return memo.value;
    },
    useCallback(callback, deps) {
      const memo = cell('callback', () => ({}));
      if (changed(memo.deps, deps)) { memo.value = callback; memo.deps = deps; }
      return memo.value;
    },
    useEffect() { cell('effect', () => ({})); },
    useSyncExternalStore: (subscribe, snapshot) => snapshot(),
  }, { get(hooks, name) { if (name in hooks) return hooks[name]; throw new Unchecked('React.' + String(name)); } });

  function textOf(node) {
    if (typeof node === 'string' || typeof node === 'number') return String(node);
    if (Array.isArray(node)) return node.map(textOf).join('');
    return node && node.$$typeof === ELEMENT && typeof node.type === 'string' ? textOf(node.props.children) : '';
  }
  function options(node) {
    if (Array.isArray(node)) return node.flatMap(options);
    // What the reader cannot choose is not chosen: a disabled option, or one in a disabled group.
    if (!node || node.$$typeof !== ELEMENT || node.props.disabled) return [];
    return node.type === 'option' ? [String(node.props.value !== undefined ? node.props.value : textOf(node.props.children))] : options(node.props.children);
  }
  function controls(type, props, at) {
    if (typeof props.onClick === 'function') {
      // As in the page, the click goes on to the elements around this one unless a handler stops it.
      const handlers = clicks.slice().reverse();
      actions.push({ id: at + ' click', what: 'a click on "' + shorten(textOf(props.children)).slice(0, 40) + '"', target: {}, run: event => handlers.every(handler => (handler(event), !event.stopped)) });
    }
    if (typeof props.onChange !== 'function') return;
    if (type === 'select') {
      for (const value of options(props.children)) if (value !== String(props.value)) actions.push({ id: at + ' option ' + value, what: 'choosing "' + value.slice(0, 40) + '" in a select', target: { value }, run: event => props.onChange(event) });
    } else if (type === 'input' && (props.type === 'checkbox' || props.type === 'radio')) {
      actions.push({ id: at + ' switch', what: 'switching a ' + props.type, target: { checked: !props.checked, value: props.value }, run: event => props.onChange(event) });
    }
  }
  function chartDetail(props) {
    const bad = value => typeof value !== 'number' || !Number.isFinite(value);
    for (const series of Array.isArray(props.series) && Array.isArray(props.categories) ? props.series : []) {
      const values = Array.isArray(series.values) ? series.values : [];
      if (values.length !== props.categories.length) return 'series "' + series.name + '" has ' + values.length + ' values for ' + props.categories.length + ' categories';
      if (values.some(bad)) return 'series "' + series.name + '" value ' + (values.findIndex(bad) + 1) + ' is ' + String(values.find(bad));
    }
    const item = Array.isArray(props.data) && props.data.find(entry => bad(entry.value) || entry.value < 0);
    return item ? '"' + item.label + '" has the value ' + String(item.value) : '';
  }

  function failed(error) {
    if (probe) return;
    const at = place(error);
    const where = at ? ' ' + at : '';
    // Thrown by the check's own code (the walk, its hooks), not by the Canvas or the SDK: no verdict on the Canvas.
    const thrownAt = (String(error && error.stack).match(/^ +at .+$/gm) || []).find(line => !/<anonymous>|node:/.test(line));
    const text = shorten((error && error.detail ? error.detail + ': ' : '') + String(error));
    const thrown = lineOfError(error) + ' ' + text;
    if (error instanceof Unchecked) note('not rendered' + where + ': the Canvas uses ' + error.message + ', which the check does not run');
    else if (error instanceof Refused) report('warning', 'render', at, error.message + ': the app may show an error instead of the Canvas');
    else if (!(error instanceof Invalid) && thrownAt && thrownAt.includes(__filename)) note('not rendered' + where + ': the check failed (' + shorten(String(error)) + ')');
    // An undeclared name does not compile, so a name that is not defined here is a global of the page.
    else if (error && error.name === 'ReferenceError' && / is not defined$/.test(error.message)) note('not rendered' + where + ': ' + error.message + ' outside the app');
    else if (present) result.thrown.push(thrown);
    // Whether this exception comes from the absence of what the Canvas read is settled by check()'s second run.
    else if (missing.size) {
      if (!result.doubts.some(doubt => doubt.thrown === thrown)) result.doubts.push({ thrown, place: at, error: text + ' The app shows this error instead of the Canvas',
        note: 'not rendered' + where + ': ' + text + ', after the Canvas read ' + [...missing].slice(0, 3).join(', ') + ', which only the app has' });
    } else report('error', 'render', at, text + ' The app shows this error instead of the Canvas');
  }

  function walk(node, at) {
    if (node == null || typeof node === 'boolean' || typeof node === 'function' || typeof node === 'symbol') return;
    if (typeof node !== 'object') {
      const string = String(node);
      if (text === 'prose') { if (string.includes('$')) for (const piece of string.split('$').slice(1)) if (hasCommand(piece.slice(0, 80))) loose.add(piece); }
      else if (text === 'plain' && string.includes('$') && string.includes('\\')) plain.set(string, labelOf);
      if (typeof node === 'number' && Number.isNaN(node)) report('warning', 'number', within(), 'a number that is NaN reaches the page as the text "NaN"');
      return;
    }
    if (Array.isArray(node)) { node.forEach((child, index) => walk(child, at + '/' + (child && child.key != null ? 'k' : index))); return; }
    if (node.$$typeof !== ELEMENT) {
      if (typeof node[Symbol.iterator] === 'function') { walk(Array.from(node), at); return; }
      if (node.$$typeof || typeof node.then === 'function') throw new Unchecked('a child that only React can render');
      throw new Invalid('Objects are not valid as a React child (found: object with keys {' + Object.keys(node).join(', ') + '})');
    }
    const { type, props, key } = node;
    const slot = key != null ? at + '#' + JSON.stringify(String(key)) : at;
    if (++depth > DEPTH) throw new Unchecked('more than ' + DEPTH + ' levels of elements');
    if (typeof type === 'string') {
      const clickable = typeof props.onClick === 'function';
      if (clickable) clicks.push(props.onClick);
      const outerText = text;
      const outerActions = actions;
      if (SOURCE.has(type)) text = null;
      // What the reader cannot reach is still rendered, but its controls are not used.
      const style = props.style || {};
      if (props.hidden || props.inert || style.display === 'none' || style.visibility === 'hidden' || style.pointerEvents === 'none') actions = null;
      if (actions && !props.disabled) controls(type, props, slot);
      if (type === 'fieldset' && props.disabled) actions = null;
      try { walk(props.children, slot + '/' + type); } finally {
        text = outerText;
        actions = outerActions;
        if (clickable) clicks.pop();
      }
    } else if (type === FRAGMENT) walk(props.children, slot + '/<>');
    else if (type === sdk.CollapsibleSection) {
      // Every section, open or not: the reader can open each.
      walk(props.title, slot + '/title');
      walk(props.children, slot + '/section');
    } else if (typeof type === 'function') {
      let instance = instances.get(slot);
      if (!instance || instance.type !== type) {
        if (instance) {
          const prefix = slot + '>';
          for (const existing of [...instances.keys()]) if (existing.startsWith(prefix)) instances.delete(existing);
        }
        instances.set(slot, instance = { type, cells: [] });
      }
      if (mounted) mounted.add(slot);
      const outerFrame = frame;
      const outerText = text;
      const outerLabelOf = labelOf;
      const outerDepth = depth;
      trail.push(names.get(type) || type.name || 'a component');
      if (stringOnly.has(type) && !labelOf) labelOf = names.get(type);
      try {
        let output;
        let passes = 0;
        do {
          if (++passes > RE_RENDERS) throw new Refused('React: Too many re-renders');
          frame = { cells: instance.cells, index: 0, again: false };
          output = type(props);
          if (instance.hooks !== undefined && instance.hooks !== frame.index) throw new Refused('React: this component calls another number of hooks than in its previous render');
          instance.hooks = frame.index;
        } while (frame.again);
        frame = outerFrame;
        if (type === sdk.Table && Array.isArray(props.headers) && props.headers.length && Array.isArray(props.rows)) {
          const uneven = props.rows.findIndex(row => Array.isArray(row) && row.length !== props.headers.length);
          if (uneven >= 0) report('warning', 'table', within(), 'row ' + (uneven + 1) + ' has ' + props.rows[uneven].length + ' cells under ' + props.headers.length + ' headers');
        }
        // The charting library below a chart measures a real page; the chart's own check of its data has run.
        if (!charts.has(type)) {
          if (type === sdk.Markdown || type === FormulaText) {
            if (!probe && typeof props.source === 'string') sources.set(props.source, type);
            text = probe ? null : 'prose';
          }
          walk(output, slot + '>');
        }
      } catch (error) {
        // In the app the first exception replaces the whole Canvas. The check goes on with the rest of
        // the page, so that one run names every component that fails and the formulas after it.
        if (charts.has(type) && error && typeof error === 'object') error.detail = chartDetail(props);
        failed(error);
      }
      frame = outerFrame;
      text = outerText;
      labelOf = outerLabelOf;
      depth = outerDepth;
      trail.pop();
    } else if (type == null) throw new Invalid('Element type is invalid: expected a string or a component but got: ' + type);
    else throw new Unchecked('an element type the check does not render');
    depth--;
  }

  // Runs the Canvas's code inside the context's time limit. False when it did not end.
  function run(body, onError) {
    context.__run = body;
    const before = process.cpuUsage();
    try { vm.runInContext('__run()', context, { timeout: RUN_MS }); return true; } catch (error) {
      if (!error || error.code !== 'ERR_SCRIPT_EXECUTION_TIMEOUT') { onError(error); return true; }
      const used = process.cpuUsage(before);
      const at = place();
      if (used.user + used.system > RUN_MS * 500) report('error', 'render', at, 'did not end within ' + RUN_MS / 1000 + ' s (an endless loop?): the app would stop answering');
      else note('not rendered' + (at ? ' ' + at : '') + ': the host was too busy to run it within ' + RUN_MS / 1000 + ' s');
      return false;
    } finally { internals.H = null; }
  }
  say({ phase: when });
  tracking = true;
  let loaded = true;
  if (!run(() => vm.runInContext(javascript, context, { filename: 'canvas.js' }), error => { loaded = false; failed(error); }) || !loaded) return;
  const Canvas = context.CanvasModule && context.CanvasModule.default;
  // The same refusal as "must default-export a component" of the compiler, for an export it could not judge.
  if (typeof Canvas !== 'function' && typeof Canvas !== 'string') {
    report('error', 'render', '', 'the default export is ' + (Canvas && Canvas.$$typeof === ELEMENT ? 'an element (<Report />), not a component (Report)' : 'not a component') + ': the app shows an error instead of the Canvas');
    return;
  }

  // ---- the first state, then the states its controls lead to, nearest first
  const snapshot = () => ({ state: canvasState, cells: [...instances].map(([at, instance]) => [at, instance, instance.cells.map(saved => Object.assign({}, saved))]) });
  function restore(from) {
    canvasState = from.state;
    host.updateState(from.state);
    instances.clear();
    for (const [at, instance, cells] of from.cells) { instances.set(at, instance); cells.forEach((saved, index) => Object.assign(instance.cells[index], saved)); }
  }
  let unserializable = 0;
  // A Set or a Map is state too; JSON alone shows both as {}.
  const kind = value => Object.prototype.toString.call(value);
  const visible = (key, value) => kind(value) === '[object Set]' ? { set: [...value] } : kind(value) === '[object Map]' ? { map: [...value] } : value;
  function signature() {
    try { return JSON.stringify([canvasState, [...instances.values()].map(instance => instance.cells.map(saved => saved.kind === 'state' ? saved.value : 0))], visible); } catch (error) { return String(unserializable++); }
  }
  // Each control is used once, from the state it first shows in, and again while it leads somewhere new
  // (a Next button; a counter stops at CHAIN): the states grow with the controls, not with their combinations.
  const rendered = new Set();
  const used = new Map();
  const pending = [];
  const limited = new Set();    // controls that still led somewhere new at their last use
  function renderState(after) {
    rendered.add(signature());
    when = after ? 'after ' + after.what : '';
    say({ phase: when || 'the first render' });
    trail.length = clicks.length = depth = 0;
    frame = null;
    text = 'plain';
    labelOf = '';
    actions = [];
    mounted = new Set();
    internals.H = dispatcher;
    const completed = run(() => walk(React.createElement(Canvas), 'canvas'), failed);
    const live = mounted;
    mounted = null;
    if (!completed) return;
    for (const key of [...instances.keys()]) if (!live.has(key)) instances.delete(key);
    const from = snapshot();
    for (const action of actions) {
      const uses = used.get(action.id) || 0;
      if (uses && !(after && after.id === action.id)) continue;
      if (uses >= CHAIN) { limited.add(action.id); continue; }
      used.set(action.id, uses + 1);
      pending.push({ action, from });
    }
  }
  renderState(null);
  const deadline = Date.now() + EXPLORE_MS;
  while (pending.length && Date.now() < deadline) {
    const { action, from } = pending.shift();
    restore(from);
    let foreign = false;
    const partial = object => new Proxy(object, { get(target, name) { if (name in target) return target[name]; foreign = true; } });
    const target = partial(action.target);
    const event = { target, currentTarget: target, stopped: false, preventDefault() {}, stopPropagation() { event.stopped = true; } };
    when = 'in the handler of ' + action.what;
    trail.length = 0;
    say({ phase: when });
    // A handler that throws in the app leaves the page as it was; one that reads more of the event than
    // a value or a checked flag is not followed.
    if (!run(() => action.run(partial(event)), () => {})) continue;
    if (foreign) result.unfollowed++;
    else if (!rendered.has(signature())) renderState(action);
  }
  // Queued once and never run; a control that waits for its second use has been used.
  const unused = pending.filter(entry => used.get(entry.action.id) === 1).length;
  if (unused) note('rendered ' + rendered.size + ' states in ' + EXPLORE_MS / 1000 + ' s; ' + unused + ' of its controls were not used');
  // One line of coverage, not one per control: a counter or a pager reaches the limit on every check.
  if (limited.size) note(limited.size + (limited.size === 1 ? ' control was' : ' controls were') + ' followed up to the limit of ' + CHAIN + ' uses; what comes after that was not rendered');
  result.states = rendered.size;
  result.controls = used.size;

  // ---- formulas of every state that was rendered
  say({ phase: 'checking the formulas' });
  when = '';
  trail.length = 0;
  actions = null;
  // Renders one text apart from the page with the real component and returns the formulas it hands to KaTeX,
  // each with KaTeX's reason when it rejects it.
  function formulasIn(type, textSource) {
    probe = [];
    internals.H = dispatcher;
    run(() => walk(React.createElement(type, { source: textSource }), 'probe'), () => {});
    const found = probe;
    probe = null;
    return found;
  }
  // One formula or text the pass cannot handle costs only itself, not the findings after it.
  const each = (items, body) => { for (const item of items) { try { body(item); } catch (error) { note('a formula was not checked: the check failed (' + shorten(error && error.message) + ')'); } } };
  each(sources, ([written, type]) => {
    if (!written.includes('$')) return;
    let marked = written;
    const restoredLiterals = [];
    for (const literal of literals) {
      const at = marked.indexOf(literal.text);
      if (at >= 0) { marked = marked.slice(0, at) + literal.restored + marked.slice(at + literal.text.length); restoredLiterals.push(literal); }
    }
    // A tab at the start of a line is indentation; anywhere else these characters are what is left of \t, \f, \b, \v, \r.
    marked = marked.replace(/[\t\f\b\v\r](?=[A-Za-z])/g, (ch, at) => ch === '\t' && !marked.slice(marked.lastIndexOf('\n', at) + 1, at).trim() ? ch : RESTORED + '\\' + CONTROL_ESCAPES[ch]);
    if (marked === written) return;
    each(formulasIn(type, marked), formula => {
      const tex = formula.tex.replace(MARKS, '');
      if (tex === formula.tex) return;
      // The formula as the literal holds it: in a table row Markdown takes the backslash of a restored \| once more.
      const held = formula.tex.replace(/([\uE000\uE001])(?!\\)/g, '$1\\');
      // A line break before a letter is most often meant; a formula is reported only where the page shows
      // $...$ as text across that break. Inside $$...$$ a new line that starts with "u" stays a new line,
      // and "$5M" before the break is an amount.
      const lineBreaksOnly = !held.includes(RESTORED);
      if (lineBreaksOnly && (formula.reason || formula.display || /^[0-9]/.test(tex) || marked.slice(marked.indexOf(held) - 2, marked.indexOf(held)) === '$$')) return;
      const onPage = held.replace(/\uE001\\n/g, '\n').replace(/\uE000\\(.)/g, (all, next) => ESCAPES[next] || next);
      // KaTeX rejects it with its backslashes as well. Where the page hands it to KaTeX as it is, that finding stands.
      if (formula.reason && formulas.has(onPage)) return;
      // The formula as the page has it now, which KaTeX may have rejected: one finding names the cause.
      formulas.delete(onPage);
      const lost = [...new Set((held.match(/[\uE000\uE001]\\(?:[A-Za-z]+|.)/g) || []).map(command => command.slice(1)))];
      // The literal that holds this formula, and the line of its first backslash in it.
      let line = lineOfText(tex);
      for (const literal of restoredLiterals) {
        const at = literal.restored.indexOf(held);
        if (at >= 0) line = 'L' + literal.lines[(literal.restored.slice(0, at).match(MARKS) || []).length];
      }
      report('error', 'backslash', line, '"' + shorten(tex) + '" reaches the page without ' + (lost.join(', ') || 'a backslash')
        + ': a quoted or template string took the backslash (\\t, \\n, \\f, \\b, \\r, \\v become control characters, before other characters it is dropped). Write each backslash twice there, or use String.raw; outside Markdown use the tex tag'
        + (formula.reason ? '. With its backslashes KaTeX rejects it as well: ' + shorten(formula.reason.replace(/^KaTeX parse error: /, '')) : ''));
    });
  });
  each(formulas, ([tex, reason]) => {
    if (reason) report('error', 'formula', lineOfText(tex), '"' + shorten(tex) + '" is shown as source: ' + shorten(reason.replace(/^KaTeX parse error: /, '')) + '. Correct the TeX; a dollar sign meant as text is \\$');
  });
  each(loose, piece => {
    // Not the source of a formula KaTeX rejected, which a tex text shows with its dollar signs.
    if (!formulas.has(piece.trim())) report('warning', 'dollar', lineOfText(piece.trim()), '"$' + shorten(piece) + '" is shown as text, not as a formula: a formula is $...$ with no space after the first sign and with a closing sign; a dollar sign meant as text is \\$');
  });
  // Text outside Markdown and tex is shown as typed. Where it holds what tex would typeset, with a TeX
  // command in it, the reader gets the source of a formula. That can be meant (a cheat sheet, a regular
  // expression), so it is a warning that names both ways out.
  each(plain, ([string, label]) => each(formulasIn(FormulaText, string), formula => {
    if (!formula.reason && hasCommand(formula.tex)) report('warning', 'plain', lineOfText(formula.tex), '"$' + shorten(formula.tex) + '$" is shown as typed: '
      + (label ? label + ' takes this text as a string, which cannot hold a formula' : 'for a formula use the tex tag (tex`...`; not inside an SVG <text>), for source shown on purpose use Code or <code>'));
  }));
}

module.exports = { check };
if (require.main === module) {
  // A promise the Canvas leaves rejected stays a notice beside the Canvas in the app; it must not end the check.
  process.on('unhandledRejection', () => {});
  // Written at once and never through process.stdout: the parent reads how far the child got if it does not end.
  const say = message => fs.writeSync(1, JSON.stringify(message) + '\n');
  const report = { findings: [], notes: [], doubts: [], thrown: [], states: 0, controls: 0, unfollowed: 0 };
  // load-bearing: a fault of the check itself must not fail a Canvas that may be fine.
  try { render(JSON.parse(fs.readFileSync(0, 'utf8')), report, say); } catch (error) { report.notes.push('not rendered: the check failed (' + shorten(error && error.message) + ')'); }
  say({ report });
  process.exit(0);
}
