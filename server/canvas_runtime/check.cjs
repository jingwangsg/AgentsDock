/* The part of `agentsdock_canvas.py check` that compiling cannot do: the Canvas is rendered once outside
 * the app, with the scripts the app loads, so that what leaves the reader with an error or a broken formula
 * is reported before the link is handed over. compile.cjs --check calls check().
 *
 * An error is only what is a defect for the reader in the app as well: an exception while rendering, a
 * formula KaTeX rejects, a formula whose backslash a JavaScript string took. The check runs for every
 * agent on every Canvas, so a doubt is a warning or is left out, and what needs the real page (effects,
 * charts' drawing, timers) is not run.
 *
 * Rendering: a walk over the element tree that calls each function component with the React hooks a
 * Canvas can import. Formulas are the ones the renderer itself hands to KaTeX, read where it calls it, so
 * a dollar sign it shows as text is never taken for one. Other states than the first are reached by
 * calling the Canvas's own handlers with what the app would pass (a select's options, a click, a checkbox).
 */
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const ts = require('./typescript/typescript.js');

const MAP_COMMENT = '\n//# sourceMappingURL=data:application/json;base64,';
// Private-use characters put before a backslash the check restores: the renderer treats them as text.
const RESTORED = '\uE000';
const RESTORED_LINE_BREAK = '\uE001';
const MARKS = /[\uE000\uE001]/g;
const CONTROL_ESCAPES = { '\t': 't', '\f': 'f', '\b': 'b', '\v': 'v', '\r': 'r' };
// States after the first are rendered until this much time has passed: check runs after every edit.
const EXPLORE_MS = 2000;
// One load or render of the Canvas. Past it the check gives up without a verdict: the limit depends on the
// host's load, not only on the Canvas.
const RENDER_MS = 20000;
// A control that leads to a new state each time it is used (a counter) is followed this many times.
const CHAIN = 40;

// What the page has that a bare JavaScript context lacks, as far as it can be given faithfully. The rest
// is recorded when the Canvas reads it, and an exception after that is not blamed on the Canvas.
const PAGE = `
var __unsupported = [], __tracking = false;
(function () {
  var noop = function () {};
  function rest(owner, target) {
    return new Proxy(target, { get: function (object, name) {
      if (name in object || typeof name === 'symbol') return object[name];
      if (__tracking) __unsupported.push(owner + '.' + name);
    } });
  }
  function element() {
    return rest('element', { style: { setProperty: noop, removeProperty: noop }, classList: { add: noop, remove: noop, toggle: noop },
      setAttribute: noop, removeAttribute: noop, addEventListener: noop, removeEventListener: noop, appendChild: noop, removeChild: noop });
  }
  globalThis.window = globalThis.self = rest('window', globalThis);
  globalThis.document = rest('document', { documentElement: element(), body: element(), head: element(), createElement: element,
    getElementById: function () { return null; }, querySelector: function () { return null; }, querySelectorAll: function () { return []; },
    addEventListener: noop, removeEventListener: noop, compatMode: 'CSS1Compat' });
  globalThis.navigator = rest('navigator', { userAgent: 'AgentsDock Canvas check', language: 'en-US', languages: ['en-US'], onLine: true });
  globalThis.console = new Proxy({}, { get: function () { return noop; } });
  // Nothing scheduled runs: the check ends with the first render of each state.
  globalThis.setTimeout = globalThis.setInterval = globalThis.requestAnimationFrame = function () { return 0; };
  globalThis.clearTimeout = globalThis.clearInterval = globalThis.cancelAnimationFrame = globalThis.queueMicrotask = noop;
  globalThis.addEventListener = globalThis.removeEventListener = globalThis.scrollTo = noop;
  globalThis.innerWidth = 1280; globalThis.innerHeight = 800; globalThis.devicePixelRatio = 2;
  globalThis.matchMedia = function (query) { return { matches: false, media: query, addEventListener: noop, removeEventListener: noop, addListener: noop, removeListener: noop }; };
  globalThis.webkit = { messageHandlers: { zedCanvas: { postMessage: function (message) { __post(message); } } } };
})();
`;

// A condition under which the check cannot tell what the app would do.
class Unchecked extends Error {}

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

// The string and template literals in which JavaScript changed a backslash before a letter: \n is a line
// break there and the backslash of \alpha is dropped (\t, \f, \b, \v, \r leave a control character, which
// the rendered text shows by itself). Each entry: the text as the program gets it, and the same text with
// those backslashes back, marked. Raw templates (String.raw, tex) and JSX attribute strings keep theirs.
function changedLiterals(source) {
  const file = ts.createSourceFile('artifact.canvas.tsx', source, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TSX);
  const found = [];
  function literal(node, raw) {
    let restored = '';
    let changed = false;
    let line = 0;
    let dollarOnLine = false;
    for (let i = 0; i < raw.length; i++) {
      const ch = raw[i];
      if (ch !== '\\') {
        restored += ch;
        dollarOnLine = ch === '$' || (dollarOnLine && ch !== '\n');
        continue;
      }
      const next = raw[++i];
      let hex;
      if (next === 'n' && /[A-Za-z]/.test(raw[i + 1] || '')) {
        // Only where a formula could span it: a dollar sign on the line before and on the line after.
        if (dollarOnLine && /^[^\n\\]*(?:\\[^n][^\n\\]*)*/.exec(raw.slice(i + 1))[0].includes('$')) { restored += RESTORED_LINE_BREAK + '\\n'; changed = true; line = line || lineOf(node, raw, i); }
        else { restored += '\n'; dollarOnLine = false; }
      } else if (next === 'x' && (hex = /^[0-9A-Fa-f]{2}/.exec(raw.slice(i + 1)))) { restored += String.fromCharCode(parseInt(hex[0], 16)); i += 2; }
      else if (next === 'u' && (hex = /^(?:\{([0-9A-Fa-f]+)\}|([0-9A-Fa-f]{4}))/.exec(raw.slice(i + 1)))) { restored += String.fromCodePoint(parseInt(hex[1] || hex[2], 16)); i += hex[0].length; }
      else if (next === '\r' || next === '\n') { if (next === '\r' && raw[i + 1] === '\n') i++; }
      else if (next in ESCAPES) restored += ESCAPES[next];
      else if (/[A-Za-z]/.test(next || '')) { restored += RESTORED + '\\' + next; changed = true; line = line || lineOf(node, raw, i); }
      else restored += next || '';
    }
    // The check's own reading of the escapes must give the text TypeScript gives, or the literal is left alone.
    if (changed && restored.replace(/\uE001\\n/g, '\n').replace(/\uE000\\/g, '') === node.text) found.push({ text: node.text, restored, line });
  }
  function lineOf(node, raw, at) {
    return file.getLineAndCharacterOfPosition(node.getStart()).line + 1 + raw.slice(0, at).split('\n').length - 1;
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
const ESCAPES = { t: '\t', f: '\f', b: '\b', v: '\v', r: '\r', n: '\n', 0: '\0' };

function check(source, bundle, parts) {
  const mapAt = bundle.lastIndexOf(MAP_COMMENT);
  const javascript = bundle.slice(0, mapAt + 1);
  const report = { javascript_bytes: Buffer.byteLength(javascript), findings: [], notes: [], states: 0, controls: 0, unfollowed: 0 };
  // load-bearing: a fault of the check itself must not fail a Canvas that may be fine.
  try { render(source, javascript, bundle.slice(mapAt + MAP_COMMENT.length), parts, report); } catch (error) { report.notes.push('not rendered: the check failed (' + shorten(error && error.message) + ')'); }
  return report;
}

const shorten = text => { const flat = String(text).replace(/\s+/g, ' ').trim(); return flat.length > 90 ? flat.slice(0, 87) + '...' : flat; };

function render(source, javascript, encodedMap, parts, result) {
  const { findings, notes } = result;
  const reported = new Set();
  function report(level, rule, place, message) {
    if (reported.has(rule + message)) return;
    reported.add(rule + message);
    findings.push({ level, rule, place, message });
  }
  function note(text) { if (!notes.includes(text)) notes.push(text); }
  const sourceMap = JSON.parse(Buffer.from(encodedMap, 'base64').toString('utf8'));
  const mappings = decodeMappings(sourceMap.mappings);
  // The first frame of the stack inside the Canvas: for an error thrown by the SDK, the call that led to it.
  function lineOfError(error) {
    const frame = /canvas\.js:(\d+):(\d+)/.exec(String(error && error.stack));
    if (!frame) return '';
    let found;
    for (const segment of mappings[frame[1] - 1] || []) { if (segment[0] > frame[2] - 1) break; found = segment; }
    return found && /artifact\.canvas\.tsx$/.test(sourceMap.sources[found[1]]) ? 'L' + found[2] : '';
  }
  // A formula's line: where the source holds its text, as written once or with doubled backslashes.
  function lineOfText(text) {
    let at = text.length > 3 ? source.indexOf(text) : -1;
    if (at < 0 && text.includes('\\')) at = source.indexOf(text.replace(/\\/g, '\\\\'));
    return at < 0 ? '' : 'L' + source.slice(0, at).split('\n').length;
  }

  // ---- the scripts the app loads, in a context of their own
  let canvasState = {};
  const context = vm.createContext({ __post(message) {
    const posted = JSON.parse(message);
    if (posted.kind === 'state') canvasState = { ...canvasState, [posted.key]: posted.value };
  } });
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

  // ---- formulas: every call the renderer makes to KaTeX
  const formulas = new Map();   // TeX of the page as written -> KaTeX's reason when it rejects it
  let restoredFormulas = null;  // while a source is rendered with its backslashes back: the marked formulas KaTeX accepts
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
    if (restoredFormulas) { if (plain !== tex && !outcome.error) restoredFormulas.push({ tex, display: options.displayMode }); }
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

  // ---- rendering
  const instances = new Map();  // path of a component in the tree -> { type, cells }: its hook state across renders
  const sources = new Map();    // Markdown and tex sources as the components got them -> the component
  const trail = [];             // components being rendered, outermost first
  let frame = null;
  let actions = null;           // controls of the state being rendered
  const clicks = [];            // onClick handlers of the elements around the one being rendered
  let prose = null;             // text a Markdown or tex being rendered shows outside code
  const dispatcher = new Proxy({
    useState(initial) {
      const cell = frame.cells[frame.index] || (frame.cells[frame.index] = { value: typeof initial === 'function' ? initial() : initial });
      frame.index++;
      const cells = frame.cells;
      cell.set = cell.set || (next => {
        const before = cell.value;
        cell.value = typeof next === 'function' ? next(before) : next;
        // Set while its own component renders: React discards that pass and renders the component again.
        if (frame && frame.cells === cells && !Object.is(before, cell.value)) frame.again = true;
      });
      return [cell.value, cell.set];
    },
    useRef(initial) {
      const cell = frame.cells[frame.index] || (frame.cells[frame.index] = { value: { current: initial } });
      frame.index++;
      return cell.value;
    },
    useMemo: create => create(),
    useCallback: callback => callback,
    useEffect() {},
    useSyncExternalStore: (subscribe, snapshot) => snapshot(),
  }, { get(hooks, name) { if (name in hooks) return hooks[name]; throw new Unchecked('React.' + String(name)); } });

  function textOf(node) {
    if (typeof node === 'string' || typeof node === 'number') return String(node);
    if (Array.isArray(node)) return node.map(textOf).join('');
    return node && node.$$typeof === ELEMENT && typeof node.type === 'string' ? textOf(node.props.children) : '';
  }
  function options(node) {
    if (Array.isArray(node)) return node.flatMap(options);
    if (!node || node.$$typeof !== ELEMENT) return [];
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
  // A dollar sign the renderer shows as text, followed by a TeX command: a formula that was not closed, or
  // has a space after its opening sign.
  const loose = new Set();
  function looseDollars(text) {
    for (const piece of text.split('$').slice(1)) {
      const command = /\\([A-Za-z]+)/.exec(piece.slice(0, 80));
      if (command && isCommand(command[1])) loose.add(piece);
    }
  }

  function walk(node, at) {
    if (node == null || typeof node === 'boolean' || typeof node === 'function' || typeof node === 'symbol') return;
    if (typeof node !== 'object') {
      if (prose) prose.push(String(node));
      if (typeof node === 'number' && Number.isNaN(node)) report('warning', 'number', 'in ' + trail.slice().reverse().join(' < '), 'a number that is NaN reaches the page as the text "NaN"');
      return;
    }
    if (Array.isArray(node)) { node.forEach((child, index) => walk(child, at + '/' + (child && child.key != null ? child.key : index))); return; }
    if (node.$$typeof !== ELEMENT) {
      if (typeof node[Symbol.iterator] === 'function') { walk(Array.from(node), at); return; }
      if (node.$$typeof || typeof node.then === 'function') throw new Unchecked('a child that only React can render');
      // React's own refusal, which the app shows instead of the Canvas.
      throw new Error('Objects are not valid as a React child (found: object with keys {' + Object.keys(node).join(', ') + '})');
    }
    const { type, props } = node;
    if (typeof type === 'string') {
      const clickable = typeof props.onClick === 'function';
      if (clickable) clicks.push(props.onClick);
      const outerProse = prose;
      const outerActions = actions;
      if (type === 'code' || type === 'pre') prose = null;
      // What the reader cannot reach is still rendered, but its controls are not used.
      const style = props.style || {};
      if (props.hidden || style.display === 'none' || style.visibility === 'hidden' || style.pointerEvents === 'none') actions = null;
      if (actions && !props.disabled) controls(type, props, at);
      try { walk(props.children, at + '/' + type); } finally {
        prose = outerProse;
        actions = outerActions;
        if (clickable) clicks.pop();
      }
    } else if (type === FRAGMENT) walk(props.children, at);
    else if (type === sdk.CollapsibleSection) {
      // Every section, open or not: the reader can open each.
      walk(props.title, at + '/title');
      walk(props.children, at + '/section');
    } else if (typeof type === 'function') {
      let instance = instances.get(at);
      if (!instance || instance.type !== type) instances.set(at, instance = { type, cells: [] });
      const outerFrame = frame;
      const outerProse = prose;
      trail.push(names.get(type) || type.name || 'a component');
      try {
        let output;
        let passes = 0;
        do {
          if (++passes > 25) throw new Error('Too many re-renders. React limits the number of renders to prevent an infinite loop.');
          frame = { cells: instance.cells, index: 0, again: false };
          output = type(props);
        } while (frame.again);
        frame = outerFrame;
        if (type === sdk.Table && Array.isArray(props.headers) && props.headers.length && Array.isArray(props.rows)) {
          const uneven = props.rows.findIndex(row => Array.isArray(row) && row.length !== props.headers.length);
          if (uneven >= 0) report('warning', 'table', 'in ' + trail.slice().reverse().join(' < '), 'row ' + (uneven + 1) + ' has ' + props.rows[uneven].length + ' cells under ' + props.headers.length + ' headers');
        }
        // The charting library below a chart measures a real page; the chart's own check of its data has run.
        if (!charts.has(type)) {
          if (type === sdk.Markdown || type === FormulaText) {
            if (!restoredFormulas && typeof props.source === 'string') sources.set(props.source, type);
            prose = restoredFormulas ? null : [];
          }
          walk(output, at + '>');
          if (prose && prose !== outerProse) prose.forEach(text => { if (text.includes('$')) looseDollars(text); });
        }
      } catch (error) {
        // In the app the first exception replaces the whole Canvas. The check goes on with the rest of
        // the page, so that one run names every component that fails and the formulas after it.
        if (charts.has(type) && error && typeof error === 'object') error.detail = chartDetail(props);
        failed(error);
      }
      frame = outerFrame;
      prose = outerProse;
      trail.pop();
    } else if (type == null) throw new Error('Element type is invalid: expected a component but got ' + type);
    else throw new Unchecked('an element type the check does not render');
  }

  let when = 'while the module loads';
  function failed(error) {
    const place = [lineOfError(error), trail.length ? 'in ' + trail.slice().reverse().join(' < ') : '', when].filter(Boolean).join(', ');
    const unsupported = [...new Set(context.__unsupported)];
    if (error && error.code === 'ERR_SCRIPT_EXECUTION_TIMEOUT') note('not rendered ' + place + ': it took longer than ' + RENDER_MS / 1000 + ' s');
    else if (error instanceof Unchecked) note('not rendered ' + place + ': the Canvas uses ' + error.message + ', which the check does not run');
    else if (error && error.name === 'ReferenceError') note('not rendered ' + place + ': ' + error.message + ' outside the app');
    else if (unsupported.length) note('not rendered ' + place + ': the Canvas reads ' + unsupported.slice(0, 3).join(', ') + ' while rendering, which only the app has');
    else report('error', 'render', place, shorten((error && error.detail ? error.detail + ': ' : '') + String(error)) + ' The app shows this error instead of the Canvas');
  }
  function run(body) {
    context.__unsupported.length = 0;
    context.__tracking = true;
    context.__run = body;
    try { vm.runInContext('__run()', context, { timeout: RENDER_MS }); return true; } catch (error) { failed(error); return false; } finally { context.__tracking = false; }
  }
  if (!run(() => vm.runInContext(javascript, context, { filename: 'canvas.js' }))) return;
  const Canvas = context.CanvasModule && context.CanvasModule.default;

  // ---- the first state, then the states its controls lead to, nearest first
  const snapshot = () => ({ state: canvasState, cells: [...instances].map(([at, instance]) => [at, instance, instance.cells.map(cell => cell.value)]) });
  function restore(from) {
    canvasState = from.state;
    host.updateState(from.state);
    instances.clear();
    for (const [at, instance, values] of from.cells) { instances.set(at, instance); values.forEach((value, index) => { instance.cells[index].value = value; }); }
  }
  let unserializable = 0;
  function signature() {
    try { return JSON.stringify([canvasState, [...instances.values()].map(instance => instance.cells.map(cell => cell.set ? cell.value : 0))]); } catch (error) { return String(unserializable++); }
  }
  // Each control is used once, from the state it first shows in, and again while it leads somewhere new
  // (a Next button; a counter stops at CHAIN): the states grow with the controls, not with their combinations.
  const rendered = new Set();
  const used = new Map();
  const pending = [];
  function renderState(after) {
    rendered.add(signature());
    when = after ? 'after ' + after.what : '';
    trail.length = 0;
    clicks.length = 0;
    actions = [];
    internals.H = dispatcher;
    const whole = run(() => walk(React.createElement(Canvas), 'canvas'));
    internals.H = null;
    if (!whole) return;
    const from = snapshot();
    for (const action of actions) {
      const uses = used.get(action.id) || 0;
      if (uses && !(after && after.id === action.id && uses < CHAIN)) continue;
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
    // A handler that throws in the app leaves the page as it was; one that reads more of the event than
    // a value or a checked flag is not followed.
    const event = { target, currentTarget: target, stopped: false, preventDefault() {}, stopPropagation() { event.stopped = true; } };
    try { action.run(partial(event)); } catch (error) { /* see above */ }
    if (foreign) result.unfollowed++;
    else if (!rendered.has(signature())) renderState(action);
  }
  if (pending.length) note('rendered ' + rendered.size + ' states in ' + EXPLORE_MS / 1000 + ' s; ' + pending.length + ' of its controls were not used');
  result.states = rendered.size;
  result.controls = used.size;

  // ---- formulas of every state that was rendered
  const literals = [...sources.keys()].some(text => text.includes('$')) ? changedLiterals(source) : [];
  actions = null;
  internals.H = dispatcher;
  for (const [text, type] of sources) {
    let marked = text;
    const lines = [];
    for (const literal of literals) {
      const at = marked.indexOf(literal.text);
      if (at >= 0) { marked = marked.slice(0, at) + literal.restored + marked.slice(at + literal.text.length); lines.push(literal.line); }
    }
    // A tab at the start of a line is indentation; anywhere else these characters are what is left of \t, \f, \b, \v, \r.
    marked = marked.replace(/[\t\f\b\v\r](?=[A-Za-z])/g, (ch, at) => ch === '\t' && !marked.slice(marked.lastIndexOf('\n', at) + 1, at).trim() ? ch : RESTORED + '\\' + CONTROL_ESCAPES[ch]);
    if (marked === text) continue;
    restoredFormulas = [];
    try { walk(React.createElement(type, { source: marked }), 'restored'); } catch (error) { /* the page as written was rendered above */ }
    for (const formula of restoredFormulas) {
      // A line break before a letter is most often meant; a formula is reported only where the page
      // shows $...$ as text across that break. Inside $$...$$ a new line that starts with "u" stays a new line.
      const lineBreaksOnly = !formula.tex.includes(RESTORED);
      if (lineBreaksOnly && (formula.display || marked.slice(marked.indexOf(formula.tex) - 2, marked.indexOf(formula.tex)) === '$$')) continue;
      const tex = formula.tex.replace(MARKS, '');
      // The formula as the page has it now, which KaTeX may have rejected: one finding names the cause.
      formulas.delete(formula.tex.replace(/\uE001\\n/g, '\n').replace(/\uE000\\([A-Za-z])/g, (all, letter) => ESCAPES[letter] || letter));
      const lost = [...new Set(formula.tex.match(/[\uE000\uE001]\\[A-Za-z]+/g).map(command => command.slice(1)))];
      report('error', 'backslash', lineOfText(tex) || (lines.length ? 'L' + Math.min(...lines) : ''), '"' + shorten(tex) + '" reaches the page without ' + lost.join(', ')
        + ': a quoted or template string took the backslash (\\t, \\n, \\f, \\b, \\r, \\v become control characters, before other letters it is dropped). Write each backslash twice there, or use String.raw; outside Markdown use the tex tag');
    }
    restoredFormulas = null;
  }
  internals.H = null;
  for (const [tex, reason] of formulas) {
    if (reason) report('error', 'formula', lineOfText(tex), '"' + shorten(tex) + '" is shown as source: ' + shorten(reason.replace(/^KaTeX parse error: /, '')) + '. Correct the TeX; a dollar sign meant as text is \\$');
  }
  for (const piece of loose) {
    // Not the source of a formula KaTeX rejected, which a tex text shows with its dollar signs.
    if (!formulas.has(piece.trim())) report('warning', 'dollar', lineOfText(piece.trim()), '"$' + shorten(piece) + '" is shown as text, not as a formula: a formula is $...$ with no space after the first sign and with a closing sign; a dollar sign meant as text is \\$');
  }
}

module.exports = { check };
