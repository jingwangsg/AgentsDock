"""Canvas storage, compilation cache, and CLI check."""
from __future__ import annotations

import asyncio
import contextlib
import io
import json
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import agentsdock_canvas as canvas  # noqa: E402

VALID_SOURCE = (
    "import { H1, Stack, Text, useCanvasState } from '@zed/canvas';\n"
    "export default function Report() {\n"
    "  const [count, setCount] = useCanvasState('count', 1);\n"
    "  return <Stack><H1>Demo</H1><Text>{count}</Text></Stack>;\n"
    "}\n"
)

needs_node = unittest.skipIf(shutil.which("node") is None, "node is not installed")

CANVAS_IMPORTING_MARKDOWN = (
    "import { Markdown, Stack } from '@zed/canvas';\n"
    "export default function Report() { return <Stack><Markdown source={'# Title\\n\\nBody with **bold**.'} /></Stack>; }\n"
)
MARKDOWN_DOCUMENT = (
    "# 回退诊断\n\n"
    "先看 **RMS** 与 `rank`，公式 $\\|x\\|_2/\\sqrt{d}$ 见 [EDM2](https://arxiv.org/abs/2312.02696)。\n\n"
    "- 第一步\n  - 子项 1\n  - 子项 2\n- 第二步\n\n"
    "```python\nprint(1)\n```\n\n"
    "| 指标 | 值 | 单位 |\n|:--|--:|:-:|\n| update RMS | 0.2 | 1 |\n\n"
    "> 引用一行\n\n"
    "$$\nL = a N^{-b}\n$$\n\n---\n\n结束。\n"
)
MARKDOWN_EDGE_CASES = {
    "loose_list": "- a\n\n- b\n\n- c\n",
    "year": "In the year\n2024. The model\n",
    "fence": "```python title=x\nprint(1)\n```\nafter\n",
    "sharp": "# F# and C#\n",
    "nested_fence": "````markdown\n```\ninner\n```\n````\n",
    "dollars": "costs \\$5 and $10 in snake_case_name\n",
    "bold_italic": "***both*** and *one* end\n",
    "pipe_rule": "a | b\n---\n",
}
# tex`…` in every place outside Markdown where a Canvas shows text, and in an element the author draws.
CANVAS_USING_TEX = r"""import { Callout, CardHeader, H1, H2, H3, Pill, Stack, Stat, Table, Text, tex } from '@zed/canvas';
const layer = 3;
export default function Report() {
  return (
    <Stack>
      <H1>{tex`Objective $\mathcal{L}(\theta)$`}</H1>
      <H2>{tex`Encoder $f_\theta$`}</H2>
      <H3>{tex`Layer $h_{${layer}}$`}</H3>
      <Text>{tex`Step size $\eta$ under a budget of \$5, with $\underline{x}$ and $\xi$`}</Text>
      <CardHeader title={tex`Decoder $g_\phi$`} subtitle={tex`reads $z$`} />
      <Stat label={tex`$\lambda$`} value={tex`$10^{-4}$`} detail={tex`per step $t$`} />
      <Pill>{tex`$k = 12$`}</Pill>
      <Callout title={tex`Target $\hat{x}$`}>{tex`within $\epsilon$ of $x$`}</Callout>
      <Table headers={['Symbol', tex`Value at $t = 0$`]} rows={[[tex`$f_\theta$`, '0.2']]} />
      <div style={{ position: 'relative', width: 200, height: 40 }}>
        <div style={{ position: 'absolute', left: 0, top: 0 }}>{tex`Readout $r_\omega(h_k)$`}</div>
      </div>
    </Stack>
  );
}
"""
# The served runtime under node: what tex`…` gives React for each kind of text.
TEX_RENDER_SCRIPT = r"""
new Function('module', 'exports', 'define', require('fs').readFileSync(BUNDLE, 'utf8'))();
const React = globalThis.__zedCanvasModules.react;
const { tex } = globalThis.__zedCanvasModules['@zed/canvas'];
// The only hook the text calls is useState, which records that it sits in an SVG <text>.
let inSvgText = false;
React.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE.H = { useState: () => [inSvgText, value => { inSvgText = value; }] };
// What the tag's element renders: one span around text and formulas, or the source alone inside an SVG <text>.
const rendered = element => element.type(element.props);
const render = element => [].concat(typeof rendered(element) === 'string' ? rendered(element) : rendered(element).props.children).filter(part => part !== '')
  .map(part => typeof part === 'string' ? part : { tag: part.type, html: part.props.dangerouslySetInnerHTML.__html });
const layer = 3;
const label = tex`Encoder $f_\theta$`;
const result = {
  wrapper: rendered(label).type,
  formula: render(label),
  value: render(tex`Layer $h_{${layer}}$ of ${'$x$'}`),
  mixed: render(tex`编码器 $f_\theta$ 输出 $z$，损失 $$\sum_i (x_i - \hat{x}_i)^2$$`),
  unparseable: render(tex`ratio $\frac{a$ here`),
  dollar: render(tex`costs \$5 and \$7`),
  unmatched: render(tex`only $5 here`),
  prices: render(tex`from $5 to $10`),
};
// React hands the span to its ref once it is in the page: an HTML parent leaves it, an SVG <text> does not.
rendered(label).props.ref({ namespaceURI: 'http://www.w3.org/1999/xhtml' });
result.insideHtml = render(label);
rendered(label).props.ref({ namespaceURI: 'http://www.w3.org/2000/svg' });
result.insideSvgText = render(label);
console.log(JSON.stringify(result));
"""
# Canvases that compile and that the reader could not open, one defect each. Each maps to the place and the
# start of the message `check` must give.
CANVASES_THAT_DO_NOT_OPEN = {
    "a cycle given to computeDAGLayout": (r"""import { Stack, Text, computeDAGLayout } from '@zed/canvas';
const NODES = [{ id: 'plan' }, { id: 'act' }, { id: 'review' }];
const EDGES = [{ source: 'plan', target: 'act' }, { source: 'act', target: 'review' }, { source: 'review', target: 'plan' }];
function Diagram() {
  const layout = computeDAGLayout({ nodes: NODES, edges: EDGES });
  return <Text>{layout.nodes.length} nodes</Text>;
}
export default function Report() { return <Stack><Text>Overview</Text><Diagram /></Stack>; }
""", "L5, in Diagram < Stack < Report", "Error: DAG layout requires a graph without cycles."),
    # The Canvas only asks whether the page has something: the exception that follows is thrown with or
    # without it, so it stays an error.
    "a cycle below a component that asks the page what it has": (r"""import { Stack, Text, computeDAGLayout } from '@zed/canvas';
function Diagram() {
  const layout = computeDAGLayout({ nodes: [{ id: 'a' }, { id: 'b' }], edges: [{ source: 'a', target: 'b' }, { source: 'b', target: 'a' }] });
  return <Text>{layout.width}</Text>;
}
export default function Report() {
  const canIdle = Boolean((window as unknown as { requestIdleCallback?: unknown }).requestIdleCallback);
  return <Stack><Text>{String(canIdle)}</Text><Diagram /></Stack>;
}
""", "L3, in Diagram < Stack < Report", "Error: DAG layout requires a graph without cycles."),
    "a page reached through a select": (r"""import { Select, Stack, Text, useCanvasState } from '@zed/canvas';
const PAGES: Record<string, { title: string; rows?: string[] }> = { overview: { title: 'Overview', rows: ['a'] }, method: { title: 'Method' } };
export default function Report() {
  const [page, setPage] = useCanvasState('page', 'overview');
  const current = PAGES[page];
  return <Stack>
    <Select label="Page" value={page} onChange={setPage} options={Object.keys(PAGES).map(id => ({ value: id, label: PAGES[id].title }))} />
    <Text>{current.title}: {current.rows!.map(row => row.toUpperCase()).join(', ')}</Text>
  </Stack>;
}
""", 'L8, in Report, after choosing "method" in a select', "TypeError: Cannot read properties of undefined (reading 'map')"),
    "the third page behind a Next button": (r"""import { Button, Stack, Text, useState } from '@zed/canvas';
const PAGES = [{ title: 'One', items: [1, 2] }, { title: 'Two', items: [3] }, { title: 'Three' }] as Array<{ title: string; items: number[] }>;
export default function Report() {
  const [index, setIndex] = useState(0);
  return <Stack>
    <Button onClick={() => setIndex(index + 1)} disabled={index === PAGES.length - 1}>Next</Button>
    <Text>{PAGES[index].title}: {PAGES[index].items.length} items</Text>
  </Stack>;
}
""", 'L7, in Report, after a click on "Next"', "TypeError: Cannot read properties of undefined (reading 'length')"),
    "a detail behind a checkbox": (r"""import { Checkbox, Stack, Text, useState } from '@zed/canvas';
const NOTES = undefined as unknown as string[];
function Detail() { return <Text>{NOTES.length}</Text>; }
export default function Report() {
  const [shown, setShown] = useState(false);
  return <Stack><Checkbox label="Details" checked={shown} onChange={setShown} />{shown && <Detail />}</Stack>;
}
""", "L3, in Detail < Stack < Report, after switching a checkbox", "TypeError: Cannot read properties of undefined (reading 'length')"),
    # JSON shows a Set as {}: the three states of these buttons must still count as three.
    "one entry of a Set held in state": (r"""import { Stack, Text, useState } from '@zed/canvas';
const DETAIL: Record<string, { note: string }> = { a: { note: 'x' }, c: { note: 'z' } };
export default function Report() {
  const [open, setOpen] = useState<Set<string>>(new Set());
  const toggle = (id: string) => setOpen(previous => { const next = new Set(previous); if (next.has(id)) next.delete(id); else next.add(id); return next; });
  return <Stack>{['a', 'b', 'c'].map(id => <div key={id}><button onClick={() => toggle(id)}>{id}</button>{open.has(id) && <Text>{DETAIL[id].note}</Text>}</div>)}</Stack>;
}
""", 'L6, in Report, after a click on "b"', "TypeError: Cannot read properties of undefined (reading 'note')"),
    # window.print is not there outside the app; the TypeError of another page does not come from that.
    "a detail beside a button that prints": (r"""import { Button, Stack, Text, useState } from '@zed/canvas';
const NOTES = undefined as unknown as string[];
export default function Report() {
  const [printed, setPrinted] = useState(false);
  const [shown, setShown] = useState(false);
  return <Stack>
    <Button onClick={() => { setPrinted(true); window.print(); }}>Print</Button>
    <Button onClick={() => setShown(true)}>Details</Button>
    <Text>{String(printed)}</Text>
    {shown && <Text>{NOTES.length}</Text>}
  </Stack>;
}
""", 'L10, in Report, after a click on "Details"', "TypeError: Cannot read properties of undefined (reading 'length')"),
    "a section that starts closed": (r"""import { CollapsibleSection, Stack, Text } from '@zed/canvas';
const DETAIL = undefined as unknown as { text: string };
function Detail() { return <Text>{DETAIL.text}</Text>; }
export default function Report() {
  return <Stack><Text>Top</Text><CollapsibleSection title="Details" defaultOpen={false}><Detail /></CollapsibleSection></Stack>;
}
""", "L3, in Detail < Stack < Report", "TypeError: Cannot read properties of undefined (reading 'text')"),
    "a chart series shorter than its categories": (r"""import { LineChart, Stack, Text } from '@zed/canvas';
export default function Report() {
  return <Stack><Text>Loss</Text><LineChart categories={[1, 2, 3]} series={[{ name: 'loss', values: [0.5, 0.4] }]} /></Stack>;
}
""", "in LineChart < Stack < Report", 'series "loss" has 2 values for 3 categories: Error: Each chart series must contain one'),
    "a chart value that is not a number": (r"""import { BarChart } from '@zed/canvas';
const VALUES = [1, Number('n/a'), 3];
export default function Report() { return <BarChart categories={['a', 'b', 'c']} series={[{ name: 'score', values: VALUES }]} />; }
""", "in BarChart < Report", 'series "score" value 2 is NaN: Error: Each chart series must contain one'),
    # Not a global the page would have: the name exists, it is read too early.
    "a name used before its declaration": (r"""import { Text } from '@zed/canvas';
export default function Report() {
  const describe = () => prefix + ' report';
  const text = describe();
  const prefix = 'Weekly';
  return <Text>{text}</Text>;
}
""", "L3, in Report", "ReferenceError: Cannot access 'prefix' before initialization"),
    "an element as the default export": (r"""import { Text } from '@zed/canvas';
function Report() { return <Text>x</Text>; }
export default <Report />;
""", "", "the default export is an element (<Report />), not a component (Report)"),
    # React refuses these two whatever the state is, so the app always shows its error.
    "an object where text goes": (r"""import { Text } from '@zed/canvas';
const ROW = { name: 'run', when: { start: 1, end: 2 } } as unknown as { name: string; when: string };
export default function Report() { return <Text>{ROW.name} at {ROW.when}</Text>; }
""", "in Text < Report", "Error: Objects are not valid as a React child (found: object with keys {start, end})"),
    "a component that is not there": (r"""import { Text } from '@zed/canvas';
const PARTS: Record<string, () => ReturnType<typeof Text>> = { summary: () => <Text>Summary</Text> };
export default function Report() { const Part = PARTS['details']; return <Part />; }
""", "in Report", "Error: Element type is invalid: expected a string or a component but got: undefined"),
}
# What React refuses and the check reproduces only through its own handling of state and hooks. The walk may
# differ from React there, so each is a warning that says the app may show an error.
CANVASES_THE_WALK_REFUSES = {
    "a state set in every render": (r"""import { Text, useState } from '@zed/canvas';
export default function Report() { const [count, setCount] = useState(0); setCount(count + 1); return <Text>{count}</Text>; }
""", "in Report", "React: Too many re-renders"),
    "a hook behind a condition": (r"""import { Button, Text, useState } from '@zed/canvas';
function Counter({ extra }: { extra: boolean }) {
  const [first] = useState(0);
  if (extra) { const [second] = useState(1); return <Text>{first + second}</Text>; }
  return <Text>{first}</Text>;
}
export default function Report() {
  const [extra, setExtra] = useState(false);
  return <><Button onClick={() => setExtra(true)}>More</Button><Counter extra={extra} /></>;
}
""", 'in Counter < Report, after a click on "More"', "React: this component calls another number of hooks than in its previous render"),
}
# What the page offers a Canvas through the host hooks and the browser, used as real Canvases use it, and
# what a reader cannot do. None of it may be reported: none of it fails in the app. Every control that the
# check must leave alone would open the page 'nowhere', which throws.
CANVAS_USING_THE_HOST = r"""import { BarChart, Button, Select, Stack, Text, useCanvasAction, useCanvasState, useEffect, useHostTheme, useMemo, useState } from '@zed/canvas';
const PAGES: Record<string, string[]> = { first: ['c', 'a', 'b'], second: ['e', 'd'] };
Promise.resolve().then(() => { throw new Error('a promise nobody awaits'); });
export default function Report() {
  const theme = useHostTheme();
  const dispatch = useCanvasAction();
  // Indexed by the state the Canvas declares: the check must give 'first', not undefined.
  const [page, setPage] = useCanvasState('page', 'first');
  // React's reset of dependent state: it ends only if useMemo keeps its value while `page` is the same.
  const sorted = useMemo(() => [...PAGES[page]].sort(), [page]);
  const [seen, setSeen] = useState(sorted);
  const [index, setIndex] = useState(0);
  if (seen !== sorted) { setSeen(sorted); setIndex(0); }
  const [copied, setCopied] = useState(false);
  const [typed, setTyped] = useState('');
  const [stamp] = useState(() => Date.now() + Math.random() + performance.now());
  const [still] = useState(() => window.matchMedia('(prefers-reduced-motion: reduce)').matches);
  const canIdle = Boolean((window as unknown as { requestIdleCallback?: unknown }).requestIdleCallback);
  const width = document.documentElement.clientWidth || window.innerWidth;
  const query = new URL('https://example.com/?run=7').searchParams.get('run');
  const base = new URL(document.baseURI).protocol + new URL('next', location.href).pathname;
  const started = new Date(performance.timeOrigin).toISOString().length + window.visualViewport!.width / screen.width;
  useEffect(() => { window.scrollTo(0, 0); document.getElementById('top')!.scrollIntoView(); }, [page]);
  return <Stack>
    <Text style={{ color: theme.text.primary }}>{sorted[index]} {String(copied)} {stamp > 0 && still ? 'still' : 'moving'} {String(canIdle)} {width} {query} {structuredClone({ a: btoa('x') }).a} {navigator.language} {base} {started}</Text>
    <Select label="Page" value={page} onChange={setPage} options={Object.keys(PAGES).map(id => ({ value: id, label: id }))} />
    <select value={page} onChange={event => setPage(event.target.value)}><option value="nowhere" disabled>Choose a page…</option><option value="first">First</option></select>
    <fieldset disabled><button onClick={() => setPage('nowhere')}>Inside a disabled fieldset</button></fieldset>
    <div style={{ display: 'none' }}><button onClick={() => setPage('nowhere')}>Not shown</button></div>
    <div style={{ visibility: 'hidden' }}><button onClick={() => setPage('nowhere')}>Not visible</button></div>
    <div hidden><button onClick={() => setPage('nowhere')}>Hidden</button></div>
    <div inert><button onClick={() => setPage('nowhere')}>Inert</button></div>
    <div style={{ pointerEvents: 'none' }}><button onClick={() => setPage('nowhere')}>Not clickable</button></div>
    <button data-page="nowhere" onClick={event => setPage(event.currentTarget.dataset.page!)}>By its data attribute</button>
    <Button onClick={() => dispatch({ type: 'askAgent', prompt: 'Refresh' })}>Ask</Button>
    <Button onClick={async () => { await navigator.clipboard.writeText('make test'); setCopied(true); }}>Copy</Button>
    <Button onClick={async () => { throw new Error('rejected'); }}>Reject</Button>
    <Button onClick={() => { if (!typed) throw new Error('nothing typed'); setIndex(1); }}>Submit</Button>
    <input value={typed} onChange={event => setTyped(event.target.value)} />
    <button onClick={() => { setIndex(index === 0 ? 1 : 0); document.querySelector<HTMLDetailsElement>('#appendix')!.open = true; }}>Other entry</button>
    <BarChart categories={[]} series={[]} />
  </Stack>;
}
"""
# What the check cannot render is said in a note and is no error: it cannot tell what the app would show.
CANVASES_NOT_RENDERED = {
    "a global only the page has": (r"""import { Text } from '@zed/canvas';
export default function Report() { return <Text>{localStorage.getItem('x')}</Text>; }
""", "not rendered L2, in Report: localStorage is not defined outside the app"),
    # The exception is gone once the read gives a value, so it comes from the missing one; the note names it.
    "a value only the page has, used": (r"""import { Text } from '@zed/canvas';
export default function Report() {
  const link = (navigator as unknown as { connection: { effectiveType: string } }).connection.effectiveType;
  return <Text>{link}</Text>;
}
""", "not rendered L3, in Report: TypeError: Cannot read properties of undefined (reading 'effectiveType'), after the Canvas read navigator.connection, which only the app has"),
    "a tree deeper than the walk follows": (r"""import { Text } from '@zed/canvas';
function Nest({ levels }: { levels: number }) { return levels ? <div><Nest levels={levels - 1} /></div> : <Text>leaf</Text>; }
export default function Report() { return <Nest levels={2000} />; }
""", "not rendered in Nest < Nest < Nest < Nest < Nest < Nest < ...: the Canvas uses more than 250 levels of elements, which the check does not run"),
    # An exception of the check's own walk, here over an element without props, is not the Canvas's.
    "an element the walk stumbles over": (r"""import { Text } from '@zed/canvas';
const HAND_MADE = { $$typeof: (<Text>x</Text> as unknown as { $$typeof: symbol }).$$typeof, type: 'div' } as unknown as string;
export default function Report() { return <Text>{HAND_MADE}</Text>; }
""", "not rendered in Text < Report: the check failed (TypeError: Cannot read properties of undefined (reading 'onClick'))"),
    "a button that always leads somewhere new": (r"""import { Button, Text, useState } from '@zed/canvas';
export default function Report() {
  const [step, setStep] = useState(0);
  if (step === 51) throw new Error('step 51');
  return <><Button onClick={() => setStep(step + 1)}>Next</Button><Text>{step}</Text></>;
}
""", "1 control was followed up to the limit of 40 uses; what comes after that was not rendered"),
    # One line, however many controls reach the limit: a pager with zoom buttons has three.
    "a pager with zoom buttons": (r"""import { Button, Text, useState } from '@zed/canvas';
export default function Report() {
  const [page, setPage] = useState(0);
  const [zoom, setZoom] = useState(100);
  return <>
    <Button onClick={() => setPage(Math.min(99, page + 1))}>Next</Button>
    <Button onClick={() => setZoom(zoom + 10)}>Zoom in</Button>
    <Button onClick={() => setZoom(zoom - 10)}>Zoom out</Button>
    <Text>Page {page + 1} of 100 at {zoom}%</Text>
  </>;
}
""", "3 controls were followed up to the limit of 40 uses; what comes after that was not rendered"),
}
# The module stops at a value only the page has. The second run, in which that read gives a value, renders the
# Canvas: what it finds in the text is reported beside the note.
CANVAS_THAT_NEEDS_THE_PAGE_TO_LOAD = r"""import { Markdown } from '@zed/canvas';
const LINK = (navigator as unknown as { connection: { effectiveType: string } }).connection.effectiveType;
export default function Report() { return <Markdown source={String.raw`Link ${LINK}: a fraction $\frac{a}{b$ here.`} />; }
"""
# More pages than the check renders in its 2 s: each button leads to a page of its own.
CANVAS_WITH_MORE_PAGES_THAN_THE_CHECK_RENDERS = r"""import { Text, useState } from '@zed/canvas';
export default function Report() {
  const [picked, setPicked] = useState(-1);
  return <>{Array.from({ length: 5000 }, (_, index) => <button key={index} onClick={() => setPicked(index)}>{'Item ' + index}</button>)}<Text>{picked}</Text></>;
}
"""
CANVAS_WITH_A_HANDLER_THAT_NEVER_ENDS = r"""import { Button, Text } from '@zed/canvas';
export default function Report() { return <><Button onClick={() => { let n = 0; while (n >= 0) n++; }}>Spin</Button><Text>x</Text></>; }
"""
CANVAS_WITH_A_MODULE_THAT_NEVER_ENDS = r"""import { Text } from '@zed/canvas';
let n = 0; while (n >= 0) n++;
export default function Report() { return <Text>{n}</Text>; }
"""
CANVAS_THAT_TAKES_ALL_MEMORY = r"""import { Text } from '@zed/canvas';
export default function Report() { const kept: number[][] = []; while (kept.length >= 0) kept.push(new Array(1_000_000).fill(1)); return <Text>{kept.length}</Text>; }
"""
# Reaches the Node process behind the page stand-ins, as a file from elsewhere could, and says what it found there.
CANVAS_REACHING_FOR_THE_PROCESS = r"""import { Text } from '@zed/canvas';
const outer = (globalThis as any).__post.constructor('return process')();
// Every process on macOS gets __CF_USER_TEXT_ENCODING.
const other = Object.keys(outer.env).filter((name: string) => !/^(TZ|LANG|LC_ALL|__CF_USER_TEXT_ENCODING)$/.test(name));
let write = 'written';
try { outer.mainModule.require('node:fs').writeFileSync(TARGET, 'x'); } catch (error) { write = String((error as { code?: string }).code); }
export default function Report() { if (other) throw new Error('other [' + other.join(',') + '] write ' + write); return <Text>x</Text>; }
"""
# Ends the render process from inside the Canvas.
CANVAS_THAT_ENDS_THE_PROCESS = r"""import { Text } from '@zed/canvas';
(globalThis as any).__post.constructor('return process')().exit(0);
export default function Report() { return <Text>x</Text>; }
"""
# check() of the runtime, called as compile.cjs calls it, after changing what the process says about itself.
CHECK_DRIVER = """
const [runtime, change] = process.argv.slice(1);
const source = require('node:fs').readFileSync(0, 'utf8');
require(runtime + '/compile.cjs').compile(source, true).then(javascript => {
  if (change === 'no node') process.execPath = '/no/such/node';
  if (change === 'no permission flags') Object.defineProperty(process, 'allowedNodeEnvironmentFlags', { value: new Set() });
  console.log(JSON.stringify(require(runtime + '/check.cjs').check(source, javascript, ['vendor.js', 'usage-bar.js', 'katex.js', 'markdown.js'])));
  process.exit(0);
});
"""
# Formulas as the renderer gets them. `source` strings are written here as the file has them: one backslash in
# a quoted or template string is the defect, not a typing error of this test.
CANVAS_WITH_BROKEN_FORMULAS = r"""import { Markdown, Stack, Text, tex } from '@zed/canvas';
const QUOTED = 'Weights $\alpha_i$ with $a \neq b$ in one line, a set $\{a, b\}$ and a share of $50\%$.';
export default function Report() {
  return <Stack>
    <Markdown source={`The step $x \to y$ at rate $\beta$,
in short $\to$.`} />
    <Markdown source={QUOTED} />
    <Markdown source={String.raw`A fraction $\frac{a}{b$ and an unclosed $\gamma + 1 here.`} />
    <Text>{tex`Label ${'$\theta_t$'} in a diagram`}</Text>
    <Text>{String.raw`The rate $\eta_t$ decays.`}</Text>
  </Stack>;
}
"""
# A table row: Markdown's splitter takes the backslash of a restored \| once more. The last formula is broken
# with its backslash too, and the page shows it as text.
CANVAS_WITH_FORMULAS_IN_A_TABLE = r"""import { Markdown } from '@zed/canvas';
export default function Report() {
  return <Markdown source={"| Formula | Meaning |\n| --- | --- |\n| $P(a \| b)$ | conditional |\n| $\alpha$ | rate |\n\nAlso $\frac{a}{$ is broken."} />;
}
"""
# Text that looks like a formula where nothing typesets it. It can be meant (a cheat sheet), so each is a
# warning; where the SDK takes a string only, the message does not name the tex tag.
CANVAS_WITH_FORMULAS_IN_PLAIN_TEXT = r"""import { Select, Table, TodoList, tex, useState } from '@zed/canvas';
export default function Report() {
  const [rate, setRate] = useState('eta');
  return <>
    <Table headers={['You write', 'You get']} rows={[[String.raw`$\alpha$`, tex`$\alpha$`]]} />
    <TodoList items={[{ id: '1', label: String.raw`Tune $\beta$`, completed: false }]} />
    <Select value={rate} onChange={setRate} options={[{ value: 'eta', label: String.raw`Rate $\eta$` }]} />
  </>;
}
"""
CANVAS_WITH_SOUND_FORMULAS = r"""import { Code, Markdown, Stack, Table, Text, tex } from '@zed/canvas';
const PROSE = String.raw`Loss $\mathcal{L} = \sum_i \alpha_i$, a set $\{a, b\}$ and $a \neq b$ on the step $x \to y$.

$$
\begin{aligned}
TAB a &= b \\
u &= c
\end{aligned}
$$
`
  + '\n\nA quoted paragraph costs \\$5 and $10, has $\\theta$ with doubled backslashes, and a block that starts with u:\n\n$$\nu = c\n$$\n\n'
  + 'Budget: $5M\nmid-year (US$): 6M\n\n'
  + '```sh\n\techo "$HOME\tand $PATH"\n```\n\nIn the shell, $HOME and $PATH are variables; `echo $A $B` prints both.';
export default function Report() {
  return <Stack>
    <Markdown source={PROSE} />
    <Text>{tex`Rate $\eta$ at \$5, from $5 to $10`}</Text>
    <Text>{String.raw`plain text keeps $HOME/$USER and costs $5 to $10`}</Text>
    <Code>{String.raw`$\alpha$ inside code is meant as source`}</Code>
    <kbd>{String.raw`$\beta$`}</kbd> <samp>{String.raw`$\gamma$`}</samp>
    <Table headers={['Symbol', 'Meaning']} rows={[[tex`$f_\theta$`, 'encoder']]} />
  </Stack>;
}
""".replace("TAB ", "\t")
CANVAS_WITH_DOUBTFUL_DATA = r"""import { Stack, Table, Text } from '@zed/canvas';
const MEAN = [1, 2].reduce((sum, value) => sum + value, 0) / [].length * 0;
export default function Report() {
  return <Stack><Text>Mean: {MEAN}</Text><Table headers={['Run', 'Score']} rows={[['a', '1'], ['b']]} /></Stack>;
}
"""
# The bundle registers window/document listeners at load; these stubs let node run it without a DOM.
NODE_DOM_STUB = """
function element() { return { style: {}, dataset: {}, children: [], setAttribute() {}, removeAttribute() {}, getAttribute() { return null },
  appendChild(child) { this.children.push(child); return child }, removeChild() {}, addEventListener() {}, removeEventListener() {},
  querySelectorAll() { return [] }, querySelector() { return null }, closest() { return null },
  getBoundingClientRect() { return { x: 0, y: 0, width: 0, height: 0 } }, textContent: '', innerHTML: '', classList: { add() {}, remove() {} } } }
globalThis.window = globalThis; globalThis.addEventListener = () => {};
globalThis.document = { ...element(), documentElement: element(), head: element(), body: element(), createElement: element,
  createTextNode(text) { return { textContent: text } }, getElementById() { return element() } };
"""


class CanvasTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_path = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def test_session_dir_rejects_bad_ids(self) -> None:
        with self.assertRaises(ValueError):
            canvas.session_dir(self.tmp_path, "../escape")
        with self.assertRaises(ValueError):
            canvas.canvas_path(self.tmp_path, "../x")
        with self.assertRaises(ValueError):
            canvas.canvas_path(self.tmp_path, "bad name")

    def test_canvas_path_accepts_consecutive_dots(self) -> None:
        assert canvas.canvas_path(self.tmp_path, "q3..final") == self.tmp_path / "q3..final.canvas.tsx"

    def test_ensure_session_dir_copies_agent_files(self) -> None:
        directory = canvas.ensure_session_dir(self.tmp_path, "sess_1")
        assert directory == self.tmp_path / "canvases" / "sess_1"
        assert (directory / "AUTHORING.md").is_file()
        assert (directory / "sdk.d.ts").is_file()
        # A chat that began before a server update holds the earlier guide; its next turn's prompt replaces it.
        (directory / "AUTHORING.md").write_text("an earlier guide")
        canvas.ensure_session_dir(self.tmp_path, "sess_1")
        assert (directory / "AUTHORING.md").read_bytes() == (canvas.RUNTIME_DIR / "AUTHORING.md").read_bytes()

    def test_state_round_trip_and_size_limit(self) -> None:
        path = self.tmp_path / "demo.canvas.tsx"
        path.write_text(VALID_SOURCE)
        assert canvas.read_state(path) == {}
        canvas.write_state(path, {"count": 3})
        assert canvas.read_state(path) == {"count": 3}
        with self.assertRaises(ValueError):
            canvas.write_state(path, {"blob": "x" * (canvas.MAX_STATE_BYTES + 1)})

    def test_list_canvases_ignores_other_files(self) -> None:
        (self.tmp_path / "a.canvas.tsx").write_text(VALID_SOURCE)
        (self.tmp_path / "a.canvas.data.json").write_text("{}")
        (self.tmp_path / ".a.canvas.build.json").write_text("{}")
        (self.tmp_path / "notes.md").write_text("x")
        names = [item["name"] for item in canvas.list_canvases(self.tmp_path)]
        assert names == ["a"]

    @needs_node
    def test_build_compiles_and_reuses_cache(self) -> None:
        path = self.tmp_path / "demo.canvas.tsx"
        path.write_text(VALID_SOURCE)
        first = canvas.build(path)
        assert first["diagnostics"] is None
        assert "CanvasModule" in first["javascript"]
        # Clients download the bundle over remote links; a source map would carry the source a second time.
        assert "sourceMappingURL" not in first["javascript"]
        assert first["runtime_version"] == canvas.runtime_version()
        cache = json.loads(canvas.build_cache_path(path).read_text())
        assert cache["source_sha256"]

        # Unchanged source must not invoke the compiler again.
        with patch.object(canvas, "compile_source", lambda *_a, **_k: self.fail("compiler re-run for unchanged source")):
            second = canvas.build(path)
        assert second["javascript"] == first["javascript"]

    @needs_node
    def test_compiler_preserves_multibyte_unicode_in_large_source(self) -> None:
        label = "中文标签" * 20000
        source = (
            "import { Text } from '@zed/canvas';\n"
            f"export default function Report() {{ return <Text>{{{json.dumps(label, ensure_ascii=False)}}}</Text>; }}\n"
        )
        javascript, diagnostics, ran = canvas.compile_source(source)
        self.assertTrue(ran)
        self.assertIsNone(diagnostics)
        self.assertEqual(javascript.lower().count("\\ufffd"), 0)
        self.assertEqual(javascript.lower().count("\\u4e2d\\u6587\\u6807\\u7b7e"), 20000)

    @needs_node
    def test_build_compiles_a_source_above_the_former_2_mib_limit(self) -> None:
        records = json.dumps([{"label": "动作质量", "note": "x" * 200, "id": index} for index in range(9000)], ensure_ascii=False)
        path = self.tmp_path / "report.canvas.tsx"
        path.write_text(VALID_SOURCE + f"export const records = {records};\n")
        # The former limit refused a source this size.
        assert 2 * 1024 * 1024 < path.stat().st_size < canvas.MAX_SOURCE_BYTES

        built = canvas.build(path)

        assert built["diagnostics"] is None
        assert "CanvasModule" in built["javascript"]

    def test_check_cli_reports_a_source_the_viewer_refuses(self) -> None:
        path = self.tmp_path / "huge.canvas.tsx"
        path.write_text(VALID_SOURCE + "// " + "x" * canvas.MAX_SOURCE_BYTES + "\n")
        completed = subprocess.run(
            [sys.executable, str(Path(canvas.__file__)), "check", str(path)],
            capture_output=True, text=True, check=False,
        )
        assert completed.returncode == 1
        assert canvas.SOURCE_TOO_LARGE in completed.stdout
        with self.assertRaises(ValueError):
            canvas.build(path)

        # Reading as text turns CRLF into LF; the file on disk is what the viewer measures.
        path.write_bytes(b"\r\n" * (canvas.MAX_SOURCE_BYTES // 2 + 1))
        completed = subprocess.run(
            [sys.executable, str(Path(canvas.__file__)), "check", str(path)],
            capture_output=True, text=True, check=False,
        )
        assert completed.returncode == 1 and canvas.SOURCE_TOO_LARGE in completed.stdout

    def test_prompt_names_why_canvas_is_unavailable(self) -> None:
        with patch.object(canvas, "node_binary", lambda: None):
            section = canvas.prompt_section(self.tmp_path, "sess_1")
        assert "Canvas is unavailable on this server" in section and "`node`" in section
        assert "tell them it is unavailable and why" in section

    def test_build_does_not_cache_transient_compile_failures(self) -> None:
        path = self.tmp_path / "demo.canvas.tsx"
        path.write_text(VALID_SOURCE)
        cache_file = canvas.build_cache_path(path)

        # node missing from PATH.
        with patch.object(canvas, "node_binary", lambda: None):
            result = canvas.build(path)
        assert result["javascript"] == "" and "node" in result["diagnostics"]
        assert not cache_file.exists()

        # node present but the compiler timed out.
        self.enterContext(patch.object(canvas, "node_binary", lambda: "/fake/node"))

        def timed_out(*_a, **_k):
            raise subprocess.TimeoutExpired("node", 1)

        with patch.object(canvas.subprocess, "run", timed_out):
            assert "timed out" in canvas.build(path)["diagnostics"]
        assert not cache_file.exists()

        # No room for the file the compiler reads the source from.
        with patch.object(canvas.tempfile, "TemporaryFile", side_effect=OSError(28, "No space left on device")):
            assert "No space left on device" in canvas.build(path)["diagnostics"]
        assert not cache_file.exists()

        # node died (signal) instead of finishing.
        with patch.object(canvas.subprocess, "run", lambda *_a, **_k: subprocess.CompletedProcess(["node"], -9, b"", b"")):
            assert canvas.build(path)["diagnostics"] == "Canvas compiler failed."
        assert not cache_file.exists()

        # A real verdict (exit 1 = compile errors) is cached.
        with patch.object(canvas.subprocess, "run", lambda *_a, **_k: subprocess.CompletedProcess(["node"], 1, b"", b"boom")):
            assert canvas.build(path)["diagnostics"] == "boom"
        assert json.loads(cache_file.read_text())["diagnostics"] == "boom"

    def test_compiler_reads_the_source_from_a_file(self) -> None:
        seen: list[bytes] = []

        def compiled(_command, **options):
            seen.append(options["stdin"].read())
            return subprocess.CompletedProcess(["node"], 0, b"compiled", b"")

        with patch.object(canvas, "node_binary", lambda: "/fake/node"), patch.object(canvas.subprocess, "run", compiled):
            assert canvas.compile_source("源码 source") == ("compiled", None, True)
        assert seen == ["源码 source".encode("utf-8")]

    @needs_node
    def test_check_cli_reports_forbidden_imports(self) -> None:
        path = self.tmp_path / "bad.canvas.tsx"
        path.write_text("import x from 'lodash';\nexport default function R() { return null }\n")
        completed = subprocess.run(
            [sys.executable, str(Path(canvas.__file__)), "check", str(path)],
            capture_output=True, text=True, check=False,
        )
        assert completed.returncode == 1
        assert "Unsupported Canvas import" in completed.stdout + completed.stderr

        path.write_text(VALID_SOURCE)
        completed = subprocess.run(
            [sys.executable, str(Path(canvas.__file__)), "check", str(path)],
            capture_output=True, text=True, check=False,
        )
        assert completed.returncode == 0, completed.stdout + completed.stderr
        assert completed.stdout.startswith("OK:")


    def runtime_copy(self) -> Path:
        """The runtime files in a directory a test can change, as a merge changes the checkout a server runs from."""
        runtime = self.tmp_path / "runtime"
        libraries = ("esbuild", "typescript", "types")
        shutil.copytree(canvas.RUNTIME_DIR, runtime, ignore=shutil.ignore_patterns(*libraries))
        for name in libraries:
            (runtime / name).symlink_to(canvas.RUNTIME_DIR / name)
        return runtime

    @needs_node
    def test_check_on_an_install_without_the_render_check_compiles_and_says_so(self) -> None:
        # An older install or a partial sync: the compiler is there, check.cjs is not.
        runtime = self.runtime_copy()
        (runtime / "check.cjs").unlink()
        path = self.tmp_path / "report.canvas.tsx"
        path.write_text(VALID_SOURCE, encoding="utf-8")
        said = io.StringIO()
        with patch.object(canvas, "RUNTIME_DIR", runtime), contextlib.redirect_stdout(said):
            status = canvas.main(["check", str(path)])
        lines = said.getvalue().splitlines()
        assert status == 0 and re.fullmatch(r"OK: report\.canvas\.tsx compiled \(\d+ bytes of JavaScript\)\.", lines[0]), lines
        assert lines[1:] == ["note: not rendered: the render check is not available on this server (canvas_runtime/check.cjs is missing); only compiling was checked"], lines

    def test_runtime_version_follows_the_runtime_files_in_a_running_process(self) -> None:
        version = canvas.runtime_version()
        assert version and len(version) == 64
        runtime = self.runtime_copy()
        with patch.object(canvas, "RUNTIME_DIR", runtime):
            assert canvas.runtime_version() == version
            # The check ships in the directory and is no part of what a client loads: a fix to it leaves the version.
            assert "check.cjs" not in canvas.RUNTIME_FILES
            (runtime / "check.cjs").write_bytes(b"// a later check\n")
            assert canvas.runtime_version() == version
            # Health and the canvases list ask on every request: unchanged files are not read again.
            with patch.object(Path, "read_bytes", side_effect=AssertionError("a runtime file was read again")):
                assert canvas.runtime_version() == version
                assert canvas.capability(self.tmp_path)["runtime_version"] == version
            later = (runtime / "markdown.js").read_bytes() + b"// a later runtime\n"
            (runtime / "markdown.js").write_bytes(later)
            changed = canvas.runtime_version()
            assert changed and changed != version
            # What clients are told and what they are served belong to the same files.
            assert canvas.capability(self.tmp_path)["runtime_version"] == changed
            assert canvas.runtime_asset_bytes("vendor.js").endswith(later)
        assert canvas.runtime_version() == version

    @needs_node
    def test_a_canvas_compiled_after_the_runtime_changed_carries_the_new_version(self) -> None:
        # The hub ran from a checkout into which a new SDK export was merged. Without a restart it compiled a
        # Canvas against the new declarations under the earlier version, for which clients held the earlier vendor.js.
        runtime = self.runtime_copy()
        path = self.tmp_path / "later.canvas.tsx"
        path.write_text("import { Text, later } from '@zed/canvas';\nexport default function Report() { return <Text>{later()}</Text>; }\n")
        with patch.object(canvas, "RUNTIME_DIR", runtime):
            before = canvas.build(path)
            assert "later" in before["diagnostics"], before["diagnostics"]
            (runtime / "sdk.d.ts").write_text((runtime / "sdk.d.ts").read_text(encoding="utf-8") + "export function later(): string;\n", encoding="utf-8")
            modules = json.loads((runtime / "modules.json").read_text(encoding="utf-8"))
            modules["@zed/canvas"].append("later")
            (runtime / "modules.json").write_text(json.dumps(modules), encoding="utf-8")
            after = canvas.build(path)
            # Not the result stored for the earlier runtime, and not its version.
            assert after["diagnostics"] is None, after["diagnostics"]
            assert after["runtime_version"] == canvas.runtime_version() != before["runtime_version"]
            assert json.loads(canvas.build_cache_path(path).read_text())["runtime_version"] == after["runtime_version"]

    def test_a_compile_during_which_the_runtime_changed_is_not_cached(self) -> None:
        runtime = self.runtime_copy()
        path = self.tmp_path / "demo.canvas.tsx"
        path.write_text(VALID_SOURCE)

        def compiled_while_a_file_is_replaced(_source: str) -> tuple[str, str | None, bool]:
            (runtime / "markdown.js").write_bytes(b"// replaced during the compile\n")
            return "compiled", None, True

        with patch.object(canvas, "RUNTIME_DIR", runtime):
            with patch.object(canvas, "compile_source", compiled_while_a_file_is_replaced):
                straddled = canvas.build(path)
            # Neither the earlier nor the later runtime produced this bundle.
            assert straddled["javascript"] == "" and straddled["diagnostics"] == canvas.RUNTIME_CHANGED
            assert not canvas.build_cache_path(path).exists()
            with patch.object(canvas, "compile_source", lambda _source: ("compiled", None, True)):
                settled = canvas.build(path)
            assert settled["javascript"] == "compiled" and settled["runtime_version"] == canvas.runtime_version()
            assert json.loads(canvas.build_cache_path(path).read_text())["runtime_version"] == settled["runtime_version"]

    @needs_node
    def test_canvas_importing_markdown_compiles_and_the_served_vendor_js_installs_it(self) -> None:
        javascript, diagnostics, ran = canvas.compile_source(CANVAS_IMPORTING_MARKDOWN)
        assert ran and diagnostics is None, diagnostics
        assert '"Markdown"' in javascript
        served = canvas.runtime_asset_bytes("vendor.js")
        assert served.startswith((canvas.RUNTIME_DIR / "vendor.js").read_bytes())
        assert (canvas.RUNTIME_DIR / "katex.js").read_bytes() in served
        assert served.endswith((canvas.RUNTIME_DIR / "markdown.js").read_bytes())
        assert canvas.runtime_asset_bytes("shell.html") == (canvas.RUNTIME_DIR / "shell.html").read_bytes()
        # WebKit before 16.4 rejects lookbehind at parse time, which would stop the whole bundle.
        assert not re.search(rb"\(\?<[=!]", served)
        # The served bytes run as one script, as the page loads them. module, exports and define
        # are shadowed as undefined (node -e defines the first two), so KaTeX's UMD wrapper sets
        # globalThis.katex for markdown.js.
        bundle = self.tmp_path / "served.js"
        bundle.write_bytes(served)
        script = NODE_DOM_STUB + f"new Function('module', 'exports', 'define', require('fs').readFileSync({json.dumps(str(bundle))}, 'utf8'))(); console.log(typeof globalThis.__zedCanvasModules['@zed/canvas'].Markdown, typeof globalThis.katex.renderToString);"
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0 and completed.stdout.strip() == "function function", completed.stdout + completed.stderr

    @needs_node
    def test_usage_bar_draws_a_total_below_its_segments_sum_as_a_full_bar(self) -> None:
        # A real report's total, estimated with float math, was 1 byte below the bytes that arrived; the SDK's bar threw
        # and the whole Canvas showed only that error.
        bundle = self.tmp_path / "served.js"
        bundle.write_bytes(canvas.runtime_asset_bytes("vendor.js"))
        script = NODE_DOM_STUB + f"""
new Function('module', 'exports', 'define', require('fs').readFileSync({json.dumps(str(bundle))}, 'utf8'))();
const React = globalThis.__zedCanvasModules.react;
const sdk = globalThis.__zedCanvasModules['@zed/canvas'];
// The only hook the bar calls is useHostTheme's useSyncExternalStore.
React.__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE.H = {{ useSyncExternalStore: (subscribe, snapshot) => snapshot() }};
// updateTheme writes CSS variables; the DOM stub has no style.setProperty.
document.documentElement.style.setProperty = () => {{}};
globalThis.__zedCanvasHost.updateTheme({{ background: '#fff', foreground: '#111', muted: '#666', border: '#ddd', accent: '#06c', kind: 'light' }});
const widths = props => {{
  try {{
    // Call the components as React would, down to the SDK's Stack: the first element with a children array.
    let node = React.createElement(sdk.UsageBar, props);
    while (!Array.isArray(node.props.children)) node = node.type(node.props);
    return node.props.children[0].props.children.map(segment => parseFloat(segment.props.style.width));
  }} catch (error) {{ return error.message; }}
}};
const segments = [{{ label: 'sent', value: 600 }}, {{ label: 'queued', value: 401 }}];
console.log(JSON.stringify({{
  short: widths({{ segments, total: 1000 }}),
  larger: widths({{ segments, total: 2002 }}),
  omitted: widths({{ segments }}),
  negative: widths({{ segments: [{{ label: 'x', value: -1 }}], total: 10 }}),
  infinite: widths({{ segments, total: Infinity }}),
}}));
"""
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        result = json.loads(completed.stdout)
        full = [600 / 1001 * 100, 401 / 1001 * 100]
        assert result["short"] == result["omitted"] == full, result
        assert result["larger"] == [600 / 2002 * 100, 401 / 2002 * 100], result
        # A negative or non-finite value is still an authoring error, as in PieChart.
        assert result["negative"] == result["infinite"] == "Usage bar values must be finite and non-negative.", result

    @needs_node
    def test_markdown_parses_and_renders_each_block_kind_with_the_bundled_react(self) -> None:
        script = NODE_DOM_STUB + f"""
require({json.dumps(str(canvas.RUNTIME_DIR / 'vendor.js'))});
const markdown = require({json.dumps(str(canvas.RUNTIME_DIR / 'markdown.js'))});
const React = globalThis.__zedCanvasModules.react;
const theme = {{ text: {{ primary: '#111', secondary: '#666', link: '#06c' }}, stroke: {{ primary: '#ccc', secondary: '#ddd' }} }};
const blocks = markdown.parseMarkdown({json.dumps(MARKDOWN_DOCUMENT)});
const tree = markdown.renderMarkdown(React, theme, blocks);
const outline = node => typeof node === 'string' ? node : Array.isArray(node) ? node.map(outline)
  : node == null ? null : {{ tag: node.type, children: React.Children.toArray(node.props.children).map(outline) }};
const edge = Object.fromEntries(Object.entries({json.dumps(MARKDOWN_EDGE_CASES)}).map(([name, text]) => [name, markdown.parseMarkdown(text)]));
console.log(JSON.stringify({{ blocks, outline: outline(tree).children, edge }}));
"""
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        result = json.loads(completed.stdout)
        blocks = result["blocks"]
        assert [block["type"] for block in blocks] == ["heading", "paragraph", "list", "code", "table", "quote", "math", "rule", "paragraph"]
        assert [node["type"] for node in blocks[1]["inlines"]] == ["text", "strong", "text", "code", "text", "math", "text", "link", "text"]
        assert blocks[1]["inlines"][7]["href"] == "https://arxiv.org/abs/2312.02696"
        assert [block["type"] for block in blocks[2]["items"][0]["blocks"]] == ["paragraph", "list"]
        assert len(blocks[2]["items"][0]["blocks"][1]["items"]) == 2
        assert blocks[3] == {"type": "code", "lang": "python", "text": "print(1)"}
        assert blocks[4]["align"] == ["left", "right", "center"] and len(blocks[4]["rows"]) == 1
        assert blocks[6]["text"] == "L = a N^{-b}"
        assert [node["tag"] for node in result["outline"]] == ["h1", "p", "ul", "pre", "div", "blockquote", "pre", "hr", "p"]
        paragraph = result["outline"][1]["children"]
        assert paragraph[1]["tag"] == "strong" and paragraph[3]["tag"] == "code" and paragraph[7]["tag"] == "a"
        assert result["outline"][2]["children"][0]["children"][1]["tag"] == "ul"

        edge = result["edge"]
        # Blank lines between items keep one list; a `1.` item interrupts a paragraph but "2024." does not.
        assert [block["type"] for block in edge["loose_list"]] == ["list"] and len(edge["loose_list"][0]["items"]) == 3
        assert [block["type"] for block in edge["year"]] == ["paragraph"]
        # An info string with more than a word still closes at the fence; the heading keeps "C#"; a four-backtick block can show ```.
        assert [block["type"] for block in edge["fence"]] == ["code", "paragraph"] and edge["fence"][0]["lang"] == "python"
        assert edge["sharp"][0]["inlines"] == [{"type": "text", "text": "F# and C#"}]
        assert edge["nested_fence"][0]["text"] == "```\ninner\n```"
        # Prose dollars, snake_case and bold italic; "a | b" above a rule is not a table.
        assert edge["dollars"][0]["inlines"] == [{"type": "text", "text": "costs $5 and $10 in snake_case_name"}]
        assert [node["type"] for node in edge["bold_italic"][0]["inlines"]] == ["strong", "text", "em", "text"]
        assert [block["type"] for block in edge["pipe_rule"]] == ["paragraph", "rule"]

    @needs_node
    def test_markdown_renders_formulas_as_mathml_and_keeps_tex_that_does_not_parse_as_source(self) -> None:
        source = "Exposure $r_i = S_i/D_i$ and $\\frac{a$ here.\n\n$$\nR_c \\approx 2.7\\,(D/N)^{0.24}\n$$"
        script = NODE_DOM_STUB + f"""
require({json.dumps(str(canvas.RUNTIME_DIR / 'vendor.js'))});
globalThis.katex = require({json.dumps(str(canvas.RUNTIME_DIR / 'katex.js'))});
const markdown = require({json.dumps(str(canvas.RUNTIME_DIR / 'markdown.js'))});
const React = globalThis.__zedCanvasModules.react;
const theme = {{ text: {{ primary: '#111', secondary: '#666', link: '#06c' }}, stroke: {{ primary: '#ccc', secondary: '#ddd' }} }};
const outline = node => typeof node === 'string' ? node
  : {{ tag: node.type, html: node.props.dangerouslySetInnerHTML && node.props.dangerouslySetInnerHTML.__html, children: React.Children.toArray(node.props.children).map(outline) }};
console.log(JSON.stringify(outline(markdown.renderMarkdown(React, theme, markdown.parseMarkdown({json.dumps(source)}))).children));
"""
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        paragraph, block = json.loads(completed.stdout)
        inline, broken = [node for node in paragraph["children"] if isinstance(node, dict)]
        assert inline["tag"] == "span" and inline["html"].startswith('<span class="katex"><math') and "<msub>" in inline["html"]
        # The hidden TeX copy is dropped: the hosts' outline and find would read it as text.
        assert "annotation" not in inline["html"] + block["html"]
        # KaTeX cannot parse it, so the reader still sees the TeX.
        assert broken == {"tag": "code", "children": ["\\frac{a"]}
        assert block["tag"] == "div" and '<math xmlns="http://www.w3.org/1998/Math/MathML" display="block">' in block["html"]

    @needs_node
    def test_markdown_renders_a_file_reference_span_as_a_link_for_a_host_that_opens_it(self) -> None:
        source = "`src/app.ts:12` `np.float32` `app.ts#L3` [`x.ts:4`](https://example.com)"
        script = NODE_DOM_STUB + f"""
require({json.dumps(str(canvas.RUNTIME_DIR / 'vendor.js'))});
const markdown = require({json.dumps(str(canvas.RUNTIME_DIR / 'markdown.js'))});
const React = globalThis.__zedCanvasModules.react;
const theme = {{ text: {{ primary: '#111', secondary: '#666', link: '#06c' }}, stroke: {{ primary: '#ccc', secondary: '#ddd' }} }};
const outline = node => typeof node === 'string' ? node
  : {{ tag: node.type, href: node.props.href, children: React.Children.toArray(node.props.children).map(outline) }};
const paragraph = () => outline(markdown.renderMarkdown(React, theme, markdown.parseMarkdown({json.dumps(source)}))).children[0].children;
const before = paragraph();
globalThis.__agentsdockOpensCodeReferences = true;
console.log(JSON.stringify({{ before, after: paragraph() }}));
"""
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        result = json.loads(completed.stdout)
        spans = {name: [node for node in nodes if node != " "] for name, nodes in result.items()}
        # Without the desktop bridge's flag (Android, older desktops) the spans stay code: a link there would do nothing.
        assert [node["tag"] for node in spans["before"]] == ["code", "code", "code", "a"]
        # A path or a line makes a span a link the desktop opens in Zed or its editor; inside a link it stays code.
        assert [(node["tag"], node.get("href")) for node in spans["after"]] == [
            ("a", "src/app.ts:12"), ("code", None), ("a", "app.ts#L3"), ("a", "https://example.com"),
        ]
        assert spans["after"][0]["children"][0]["tag"] == "code" and spans["after"][3]["children"][0]["tag"] == "code"

    @needs_node
    def test_check_accepts_tex_in_each_text_place_and_refuses_it_called_or_used_as_a_string(self) -> None:
        path = self.tmp_path / "formulas.canvas.tsx"

        def check(source: str) -> subprocess.CompletedProcess[str]:
            path.write_text(source, encoding="utf-8")
            return subprocess.run([sys.executable, str(Path(canvas.__file__)), "check", str(path)], capture_output=True, text=True, check=False)

        completed = check(CANVAS_USING_TEX)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        # A call takes a quoted string, where '\theta' is already a tab and "heta". Markdown takes formulas in its
        # source string, and a chart draws its labels as SVG text.
        wrong = (
            CANVAS_USING_TEX.replace("import {", "import { LineChart, Markdown,")
            .replace("tex`Encoder $f_\\theta$`", "tex('Encoder $f_\\theta$')")
            .replace("<Pill>", "<Markdown source={tex`$x$`} /><LineChart categories={[1]} series={[{ name: 'a', values: [1] }]} yLabel={tex`$x$`} /><Pill>")
        )
        completed = check(wrong)
        assert completed.returncode == 1 and "3 issue(s)" in completed.stdout, completed.stdout + completed.stderr
        assert "TS2345" in completed.stdout and "TemplateStringsArray" in completed.stdout, completed.stdout
        assert completed.stdout.count("TS2322") == 2, completed.stdout

    @needs_node
    def test_the_guides_example_passes_check(self) -> None:
        guide = (canvas.RUNTIME_DIR / "AUTHORING.md").read_text(encoding="utf-8")
        examples = re.findall(r"```tsx\n(.*?)```", guide, re.S)
        # The diagram agents copy: node and edge labels and a table cell that hold formulas.
        assert len(examples) == 1 and examples[0].count("tex`") >= 4, examples
        _javascript, diagnostics, ran = canvas.compile_source(examples[0])
        assert ran and diagnostics is None, diagnostics

    @needs_node
    def test_tex_typesets_formulas_and_shows_the_source_where_it_cannot(self) -> None:
        bundle = self.tmp_path / "served.js"
        bundle.write_bytes(canvas.runtime_asset_bytes("vendor.js"))
        script = NODE_DOM_STUB + TEX_RENDER_SCRIPT.replace("BUNDLE", json.dumps(str(bundle)))
        completed = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=False)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        result = json.loads(completed.stdout)
        # One element: a flex or grid box that centres a label would otherwise lay each formula out as its own item.
        assert result["wrapper"] == "span"
        text, formula = result["formula"]
        # The template is raw: \theta reaches KaTeX as written, not as a tab and "heta".
        assert text == "Encoder " and formula["tag"] == "span", result["formula"]
        assert formula["html"].startswith('<span class="katex"><math') and "<msub><mi>f</mi><mi>θ</mi></msub>" in formula["html"]
        # As in Markdown, no hidden TeX copy for the hosts' outline and find to read.
        assert "annotation" not in formula["html"]
        # A ${value} is part of the text, formulas included.
        assert [part if isinstance(part, str) else "formula" for part in result["value"]] == ["Layer ", "formula", " of ", "formula"]
        assert "<msub><mi>h</mi><mn>3</mn></msub>" in result["value"][1]["html"]
        # One label holds text and several formulas; $$…$$ is a display formula, $…$ is not.
        assert [part if isinstance(part, str) else "formula" for part in result["mixed"]] == ["编码器 ", "formula", " 输出 ", "formula", "，损失 ", "formula"]
        assert ['display="block"' in part["html"] for part in result["mixed"] if not isinstance(part, str)] == [False, False, True]
        # TeX that KaTeX cannot parse stays readable; \$ is a dollar sign; a lone or a price dollar is text.
        assert result["unparseable"] == ["ratio ", "$\\frac{a$", " here"]
        assert "".join(result["dollar"]) == "costs $5 and $7"
        assert result["unmatched"] == ["only $5 here"] and result["prices"] == ["from $5 to $10"]
        # An SVG <text> renders no HTML, so the label would be empty there.
        assert result["insideHtml"] == result["formula"]
        assert result["insideSvgText"] == ["Encoder $f_\\theta$"]

class CanvasCheckTests(unittest.TestCase):
    """`check` also runs the Canvas once (canvas_runtime/check.cjs): what breaks it when it is opened."""

    def setUp(self) -> None:
        self.tmp_path = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def report(self, source: str, scripts: tuple[str, ...] = canvas.VENDOR_SCRIPTS) -> dict:
        output, diagnostics, ran = canvas.compile_source(source, arguments=("--check", *scripts))
        # Each fixture compiles, which is all `check` asked before; and the check always ends with its report.
        assert ran and diagnostics is None, diagnostics
        return json.loads(output)

    @needs_node
    def test_an_exception_on_the_first_or_a_later_page_is_an_error_with_its_line(self) -> None:
        for name, (source, place, message) in CANVASES_THAT_DO_NOT_OPEN.items():
            with self.subTest(name):
                report = self.report(source)
                assert [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("error", "render", place)], report
                assert report["findings"][0]["message"].startswith(message) and report["notes"] == [], report

    @needs_node
    def test_what_only_the_walk_refuses_is_a_warning(self) -> None:
        for name, (source, place, message) in CANVASES_THE_WALK_REFUSES.items():
            with self.subTest(name):
                report = self.report(source)
                assert [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("warning", "render", place)], report
                assert report["findings"][0]["message"] == message + ": the app may show an error instead of the Canvas", report

    @needs_node
    def test_what_the_host_and_the_browser_give_a_canvas_is_not_reported(self) -> None:
        report = self.report(CANVAS_USING_THE_HOST)
        assert report["findings"] == [] and report["notes"] == [], report
        # The bundle is the one the app gets. The second page, the other entry and the state after the copy were
        # rendered; only the handler that reads its element's data attribute was not followed.
        assert report["javascript_bytes"] == len(canvas.compile_source(CANVAS_USING_THE_HOST)[0].encode()), report
        assert report["states"] >= 4 and report["unfollowed"] == 1, report

    @needs_node
    def test_keyed_single_child_remount_resets_state_without_false_render_error(self) -> None:
        datasets = r"""import { Button, CollapsibleSection, Stack, Text, useState } from '@zed/canvas';
const DATASETS: Record<'train' | 'eval', { defaultMetric: string; metrics: Record<string, { label: string }> }> = {
  train: { defaultMetric: 'loss', metrics: { loss: { label: 'Loss' } } },
  eval: { defaultMetric: 'acc', metrics: { acc: { label: 'Accuracy' } } },
};
function Panel({ dataset }: { dataset: { defaultMetric: string; metrics: Record<string, { label: string }> } }) {
  const [metric] = useState(dataset.defaultMetric);
  return <Text>{dataset.metrics[metric].label}</Text>;
}
"""
        cases = {
            "single child inside host element": datasets + r"""
export default function Report() {
  const [tab, setTab] = useState<'train' | 'eval'>('train');
  return <Stack>
    <Button onClick={() => setTab(tab === 'train' ? 'eval' : 'train')}>Switch</Button>
    <div><Panel key={tab} dataset={DATASETS[tab]} /></div>
  </Stack>;
}
""",
            "single child returned directly by component": datasets + r"""
function View({ tab }: { tab: 'train' | 'eval' }) {
  return <Panel key={tab} dataset={DATASETS[tab]} />;
}
export default function Report() {
  const [tab, setTab] = useState<'train' | 'eval'>('train');
  return <Stack>
    <Button onClick={() => setTab(tab === 'train' ? 'eval' : 'train')}>Switch</Button>
    <View tab={tab} />
  </Stack>;
}
""",
            "keyed host, section, and fragment wrappers": datasets + r"""
export default function Report() {
  const [tab, setTab] = useState<'train' | 'eval'>('train');
  return <Stack>
    <Button onClick={() => setTab(tab === 'train' ? 'eval' : 'train')}>Switch</Button>
    <div key={tab}><Panel dataset={DATASETS[tab]} /></div>
    <CollapsibleSection key={tab} title={tab}><Panel dataset={DATASETS[tab]} /></CollapsibleSection>
    {tab === 'train' ? <><Panel dataset={DATASETS[tab]} /></> : <Panel dataset={DATASETS[tab]} />}
  </Stack>;
}
""",
            "remounting an earlier key does not resurrect stale state": r"""import { Button, Stack, Text, useState } from '@zed/canvas';
function StageView({ stage }: { stage: number }) {
  const [mountedAt] = useState(stage);
  if (mountedAt !== stage) throw new Error('resurrected');
  return <Text>{mountedAt}</Text>;
}
export default function Report() {
  const [stage, setStage] = useState(0);
  const key = stage === 1 ? 'b' : 'a';
  return <Stack>
    <Button onClick={() => setStage(Math.min(2, stage + 1))} disabled={stage === 2}>Next</Button>
    <div><StageView key={key} stage={stage} /></div>
  </Stack>;
}
""",
        }
        for name, source in cases.items():
            with self.subTest(name):
                report = self.report(source)
                assert report["findings"] == [] and report["notes"] == [], report
                assert report["states"] >= 2, report
        # Without a key, React reuses the single child instance and the stale state really throws.
        unkeyed = datasets + r"""
export default function Report() {
  const [tab, setTab] = useState<'train' | 'eval'>('train');
  return <Stack>
    <Button onClick={() => setTab('eval')}>Switch</Button>
    <div><Panel dataset={DATASETS[tab]} /></div>
  </Stack>;
}
"""
        report = self.report(unkeyed)
        assert [(finding["level"], finding["rule"]) for finding in report["findings"]] == [("error", "render")], report
        assert "Cannot read properties of undefined (reading 'label')" in report["findings"][0]["message"], report

    @needs_node
    def test_what_the_check_cannot_render_is_a_note(self) -> None:
        for name, (source, note) in CANVASES_NOT_RENDERED.items():
            with self.subTest(name):
                report = self.report(source)
                assert report["findings"] == [] and report["notes"] == [note], report
        # The pages rendered and the controls left over add up to the 5,000 buttons and the first page.
        report = self.report(CANVAS_WITH_MORE_PAGES_THAN_THE_CHECK_RENDERS)
        left = re.fullmatch(r"rendered (\d+) states in 2 s; (\d+) of its controls were not used", report["notes"][0])
        assert report["findings"] == [] and len(report["notes"]) == 1 and left, report
        assert int(left[1]) == report["states"] and int(left[1]) + int(left[2]) == 5001 and int(left[2]) > 0, report
        report = self.report(CANVAS_THAT_NEEDS_THE_PAGE_TO_LOAD)
        assert [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("error", "formula", "L3")], report
        assert report["notes"] == ["not rendered L2, while the module loads: TypeError: Cannot read properties of undefined (reading 'effectiveType'), "
                                   "after the Canvas read navigator.connection, which only the app has"], report
        # A fault of the check itself, here a script of the page that is not there, does not fail the Canvas either.
        report = self.report(VALID_SOURCE, scripts=("no-such-script.js",))
        assert report["findings"] == [] and len(report["notes"]) == 1 and report["notes"][0].startswith("not rendered: the check failed (ENOENT"), report

    @needs_node
    def test_code_that_does_not_end_or_takes_all_memory_is_an_error_that_names_where(self) -> None:
        for source, place in ((CANVAS_WITH_A_HANDLER_THAT_NEVER_ENDS, 'in the handler of a click on "Spin"'), (CANVAS_WITH_A_MODULE_THAT_NEVER_ENDS, "while the module loads")):
            started = time.monotonic()
            report = self.report(source)
            assert [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("error", "render", place)], report
            assert report["findings"][0]["message"] == "did not end within 10 s (an endless loop?): the app would stop answering", report
            assert time.monotonic() - started < 40
        # The render process is ended by its heap limit, or by the Canvas: without its report the Canvas does not pass.
        for source, place, reason in ((CANVAS_THAT_TAKES_ALL_MEMORY, "the first render", ""), (CANVAS_THAT_ENDS_THE_PROCESS, "while the module loads", "status 0)")):
            report = self.report(source)
            assert [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("error", "render", place)], report
            assert report["findings"][0]["message"].startswith("running the Canvas ended without a result (" + reason), report

    @needs_node
    def test_a_render_that_cannot_start_is_a_note_and_a_node_without_permission_flags_still_renders(self) -> None:
        def driven(source: str, change: str) -> dict:
            completed = subprocess.run(["node", "-e", CHECK_DRIVER, str(canvas.RUNTIME_DIR), change], input=source, capture_output=True, text=True, check=False)
            assert completed.returncode == 0, completed.stderr
            return json.loads(completed.stdout)

        report = driven(VALID_SOURCE, "no node")
        assert report["findings"] == [] and report["notes"] == ["not rendered: the check could not start its render (Error: spawnSync /no/such/node ENOENT)"], report
        # As on a Node without the permission model: the Canvas is rendered all the same, and can then write a file.
        target = self.tmp_path / "written-by-the-canvas"
        report = driven(CANVAS_REACHING_FOR_THE_PROCESS.replace("TARGET", json.dumps(str(target))), "no permission flags")
        assert report["findings"][0]["message"].endswith("write written The app shows this error instead of the Canvas") and target.is_file(), report

    @needs_node
    def test_the_canvas_runs_in_a_process_without_the_agents_environment(self) -> None:
        target = self.tmp_path / "written-by-the-canvas"
        source = CANVAS_REACHING_FOR_THE_PROCESS.replace("TARGET", json.dumps(str(target)))
        with patch.dict(canvas.os.environ, {"AGENTSDOCK_AGENT_TOKEN": "a-token", "ANTHROPIC_API_KEY": "a-key", "LD_LIBRARY_PATH": "/no-such-library-directory"}):
            for name in ("DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH", "NODE_ICU_DATA"):
                canvas.os.environ.pop(name, None)
            message = self.report(source)["findings"][0]["message"]
        # Beside the zone and the locale, only what a node binary may need to start reaches the Canvas's process.
        assert message.startswith("Error: other [LD_LIBRARY_PATH] write "), message
        permission = subprocess.run(["node", "-p", "['--permission', '--experimental-permission'].some(flag => process.allowedNodeEnvironmentFlags.has(flag))"],
                                    capture_output=True, text=True, check=False).stdout.strip()
        # Best effort: only a Node with the permission model denies the write.
        if permission == "true":
            assert message.startswith("Error: other [LD_LIBRARY_PATH] write ERR_ACCESS_DENIED") and not target.exists(), message

    @needs_node
    def test_a_formula_the_reader_would_not_see_is_an_error_and_a_dollar_sign_shown_as_text_is_not(self) -> None:
        findings = self.report(CANVAS_WITH_BROKEN_FORMULAS)["findings"]
        said = {rule: sorted((finding["message"].split(":")[0], finding["place"]) for finding in findings if finding["rule"] == rule) for rule in ("backslash", "formula", "plain", "dollar")}
        # \t and \b became a tab and a backspace, \n a line break; the backslash of \alpha, \{ and \% was dropped.
        # Each names what was lost, on the line of the formula, also for one as short as $\to$.
        assert said["backslash"] == [
            ('"50\\%" reaches the page without \\%', "L2"), ('"\\alpha_i" reaches the page without \\alpha', "L2"),
            ('"\\beta" reaches the page without \\beta', "L5"), ('"\\theta_t" reaches the page without \\theta', "L9"),
            ('"\\to" reaches the page without \\to', "L6"), ('"\\{a, b\\}" reaches the page without \\{, \\}', "L2"),
            ('"a \\neq b" reaches the page without \\neq', "L2"), ('"x \\to y" reaches the page without \\to', "L5"),
        ], findings
        # KaTeX rejects it, so the page shows the source; the backspace formula above is not reported a second time.
        assert said["formula"] == [('"\\frac{a}{b" is shown as source', "L8")], findings
        # Outside Markdown and tex nothing typesets it; that can be meant, so it is a warning like the open formula.
        assert said["plain"] == [('"$\\eta_t$" is shown as typed', "L10")], findings
        assert said["dollar"] == [('"$\\gamma + 1 here." is shown as text, not as a formula', "L8")], findings
        assert {finding["rule"]: finding["level"] for finding in findings} == {"backslash": "error", "formula": "error", "plain": "warning", "dollar": "warning"}
        # Raw templates, doubled backslashes, amounts (also across a line break), shell variables, an escaped
        # dollar, code, kbd and samp, a tab that indents and a line that starts with "u" inside $$...$$: shown as meant.
        assert self.report(CANVAS_WITH_SOUND_FORMULAS)["findings"] == []

    @needs_node
    def test_a_formula_in_a_table_row_and_one_in_plain_text_are_each_reported(self) -> None:
        report = self.report(CANVAS_WITH_FORMULAS_IN_A_TABLE)
        assert report["notes"] == [] and [(finding["level"], finding["rule"], finding["place"]) for finding in report["findings"]] == [("error", "backslash", "L3")] * 3, report
        said = [finding["message"] for finding in report["findings"]]
        assert [message.split(":")[0] for message in said] == ['"P(a | b)" reaches the page without \\|', '"\\alpha" reaches the page without \\alpha', '"\\frac{a}{" reaches the page without \\frac'], said
        assert said[2].endswith("With its backslashes KaTeX rejects it as well: Unexpected end of input in a macro argument, expected '}' at end of input: \\frac{a}{") and "KaTeX rejects" not in said[1], said
        findings = self.report(CANVAS_WITH_FORMULAS_IN_PLAIN_TEXT)["findings"]
        assert [(finding["level"], finding["rule"], finding["place"], finding["message"]) for finding in findings] == [
            ("warning", "plain", "L5", '"$\\alpha$" is shown as typed: for a formula use the tex tag (tex`...`; not inside an SVG <text>), for source shown on purpose use Code or <code>'),
            ("warning", "plain", "L6", '"$\\beta$" is shown as typed: TodoList takes this text as a string, which cannot hold a formula'),
            ("warning", "plain", "L7", '"$\\eta$" is shown as typed: Select takes this text as a string, which cannot hold a formula'),
        ], findings

    @needs_node
    def test_data_that_renders_but_looks_wrong_is_a_warning(self) -> None:
        findings = self.report(CANVAS_WITH_DOUBTFUL_DATA)["findings"]
        assert [(finding["level"], finding["rule"], finding["message"]) for finding in findings] == [
            ("warning", "number", 'a number that is NaN reaches the page as the text "NaN"'),
            ("warning", "table", "row 2 has 1 cells under 2 headers"),
        ], findings

    @needs_node
    def test_check_cli_says_what_it_found_and_fails_only_for_an_error(self) -> None:
        path = self.tmp_path / "report.canvas.tsx"

        def check(source: str) -> subprocess.CompletedProcess[str]:
            path.write_text(source, encoding="utf-8")
            return subprocess.run([sys.executable, str(Path(canvas.__file__)), "check", str(path)], capture_output=True, text=True, check=False)

        source, place, message = CANVASES_THAT_DO_NOT_OPEN["a cycle given to computeDAGLayout"]
        completed = check(source)
        lines = completed.stdout.splitlines()
        assert completed.returncode == 1, completed.stdout + completed.stderr
        assert re.fullmatch(r"FAILED: report\.canvas\.tsx compiled \(\d+ bytes of JavaScript\), but it does not render as written: 1 error\(s\), 0 warning\(s\)\.", lines[0]), lines
        assert lines[1] == f"error [render] {place}: {message} The app shows this error instead of the Canvas" and len(lines) == 2, lines
        # A warning and a note are said and do not fail the check; a clean file gets the one line it always got.
        completed = check(CANVAS_WITH_DOUBTFUL_DATA)
        lines = completed.stdout.splitlines()
        assert completed.returncode == 0 and len(lines) == 3, completed.stdout + completed.stderr
        assert re.fullmatch(r"OK: report\.canvas\.tsx compiled \(\d+ bytes of JavaScript\)\. 2 warning\(s\):", lines[0]) and lines[2] == "warning [table] in Table < Stack < Report: row 2 has 1 cells under 2 headers", lines
        source, note = CANVASES_NOT_RENDERED["a global only the page has"]
        completed = check(source)
        lines = completed.stdout.splitlines()
        assert completed.returncode == 0 and re.fullmatch(r"OK: report\.canvas\.tsx compiled \(\d+ bytes of JavaScript\)\.", lines[0]) and lines[1:] == [f"note: {note}"], completed.stdout + completed.stderr
        completed = check(CANVAS_USING_THE_HOST)
        assert completed.returncode == 0 and re.fullmatch(r"OK: report\.canvas\.tsx compiled \(\d+ bytes of JavaScript\)\.\n", completed.stdout), completed.stdout + completed.stderr


ANCHOR = {"canvas_id": "summary", "tag": "td", "text": "loss 2.41", "html": "<td>loss 2.41</td>"}


class CanvasCommentTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_path = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = self.tmp_path / "report.canvas.tsx"
        self.path.write_text(VALID_SOURCE)

    def test_comments_round_trip_beside_the_canvas(self) -> None:
        assert canvas.read_comments(self.path) == []
        canvas.write_comments(self.path, [{"id": "cmt_1", "messages": []}])
        assert (self.tmp_path / "report.canvas.comments.json").is_file()
        assert canvas.read_comments(self.path) == [{"id": "cmt_1", "messages": []}]
        # The comments file is not a canvas.
        assert [item["name"] for item in canvas.list_canvases(self.tmp_path)] == ["report"]

    def test_activity_cannot_crowd_the_answers_out_of_the_comments_file(self) -> None:
        first = {"status": "done", "text": "First", "steps": [{"id": "a", "output": "测" * 1000}]}
        last = {"status": "done", "text": "Last", "steps": [{"id": "b", "title": "Checked"}]}
        with patch.object(canvas, "MAX_COMMENTS_BYTES", 1024):
            canvas.write_comments(self.path, [{"messages": [{"reply": first}, {"reply": last}]}])
            with self.assertRaises(ValueError):
                canvas.write_comments(self.path, [{"messages": [{"body": "x" * 1024}]}])
        saved = canvas.read_comments(self.path)[0]["messages"]
        assert saved[0]["reply"] == {"status": "done", "text": "First"}
        assert saved[1]["reply"] == last

    def test_anchor_and_message_validation(self) -> None:
        assert canvas.comment_anchor({**ANCHOR, "text": "x" * 900})["text"] == "x" * 400
        assert canvas.comment_anchor({"canvas_id": None, "tag": "div"})["canvas_id"] is None
        for bad in ({"canvas_id": "a", "tag": "<script>"}, {"tag": "div", "canvas_id": ""}, "div"):
            with self.assertRaises(ValueError):
                canvas.comment_anchor(bad)
        assert canvas.comment_message({"mode": "ask", "body": " why? ", "revision": 7}) == ("ask", "why?", 7)
        for bad in ({"mode": "fix", "body": "x", "revision": 1}, {"mode": "ask", "body": "  ", "revision": 1}, {"mode": "ask", "body": "x", "revision": True}):
            with self.assertRaises(ValueError):
                canvas.comment_message(bad)

    def test_prompt_keeps_questions_from_editing(self) -> None:
        ask, ask_display = canvas.comment_prompt(self.path, 7, canvas.comment_anchor(ANCHOR), "ask", "为什么这么高？", follow_up=False)
        assert "question" in ask and "do not modify the canvas" in ask
        assert 'data-canvas-id="summary"' in ask and "revision 7" in ask and "Question: 为什么这么高？" in ask
        assert ask_display == "Canvas question on report · summary · loss 2.41: 为什么这么高？"
        edit, edit_display = canvas.comment_prompt(self.path, 7, canvas.comment_anchor({"canvas_id": None, "tag": "h1", "text": "Title"}), "edit", "make it shorter", follow_up=True)
        assert "Change the canvas file" in edit and "do not modify" not in edit
        assert "continues an earlier comment thread" in edit
        assert edit_display == "Canvas edit on report · <h1> Title: make it shorter"

    def test_an_edit_request_is_told_by_the_prompts_first_line_whatever_its_element_html_quotes(self) -> None:
        def prompt(mode, html="<td>loss 2.41</td>"):
            return canvas.comment_prompt(self.path, 7, canvas.comment_anchor({**ANCHOR, "html": html}), mode, "x", follow_up=False)[0]
        assert canvas.edit_request_path(prompt("edit")) == str(self.path)
        assert canvas.edit_request_path(prompt("ask")) is None
        # The selected element shows an earlier comment's prompt: its HTML holds the other mode's instruction.
        assert canvas.edit_request_path(prompt("ask", "<pre>x\n\n" + canvas.EDIT_INSTRUCTION + "\n\nRequest: delete it</pre>")) is None
        assert canvas.edit_request_path(prompt("edit", "<pre>x\n\n" + canvas.ASK_INSTRUCTION + "\n\nQuestion: why?</pre>")) == str(self.path)
        # After a thread's earlier exchanges the first line is an earlier prompt's: the mode is read before they are added.
        assert canvas.edit_request_path(canvas.with_earlier_exchanges(prompt("edit"), [("why?", "Because.")])) is None
        assert canvas.edit_request_path("Question: and then?") is None

    def test_resolve_replies_follows_queue_start_and_finish(self) -> None:
        def message(turn):
            return {"id": "m", "turn": turn, "reply": {"status": "queued"}}
        queued = message({"run_id": None, "queued_id": "q1"})
        running = message({"run_id": "run_b", "queued_id": None})
        stopped = message({"run_id": "run_c", "queued_id": None})
        cancelled = message({"run_id": None, "queued_id": "q2"})
        done = {"id": "m", "turn": {"run_id": "run_z"}, "reply": {"status": "done", "text": "kept"}}
        threads = [{"messages": [queued, running, stopped, cancelled, done]}]
        events = [
            {"type": "turn_started", "run_id": "run_b"},
            {"type": "turn_started", "run_id": "run_a", "queued_id": "q1"},
            {"type": "turn_finished", "run_id": "run_a", "exit_code": 0, "result_text": "Because the 1B run", "ts": "t1"},
            {"type": "turn_started", "run_id": "run_c"},
            {"type": "turn_stopped", "run_id": "run_c", "ts": "t2"},
            {"type": "turn_unqueued", "queued_id": "q2", "ts": "t3"},
            {"type": "turn_finished", "run_id": "run_z", "exit_code": 0, "result_text": "never read"},
        ]
        assert canvas.resolve_replies(threads, iter(events)) is True
        assert queued["turn"]["run_id"] == "run_a"
        assert queued["reply"] == {"status": "done", "text": "Because the 1B run", "finished_at": "t1"}
        assert running["reply"] == {"status": "running"}
        assert stopped["reply"]["status"] == "stopped"
        assert cancelled["reply"]["status"] == "cancelled"
        assert done["reply"]["text"] == "kept"
        # Nothing unfinished: the event log is not read at all.
        assert canvas.resolve_replies([{"messages": [done]}], iter(())) is False

    def test_failed_turn_and_long_answer(self) -> None:
        failing = {"turn": {"run_id": "r"}, "reply": None}
        canvas.resolve_replies([{"messages": [failing]}], [{"type": "turn_finished", "run_id": "r", "exit_code": 1, "result_text": "x" * (canvas.MAX_REPLY_CHARS + 5)}])
        assert failing["reply"]["status"] == "failed"
        assert len(failing["reply"]["text"]) == canvas.MAX_REPLY_CHARS

    def test_a_comments_timeline_text_is_recovered_from_the_prompt_its_agent_was_sent(self) -> None:
        anchors = (canvas.comment_anchor({**ANCHOR, "html": "<td>loss\n2.41</td>"}),
                   canvas.comment_anchor({"canvas_id": None, "tag": "h1", "text": ""}))
        for anchor in anchors:
            for mode, body, follow_up in (("ask", "为什么这么高？\nand the second line", False), ("edit", "make it shorter", True)):
                prompt, display = canvas.comment_prompt(self.path, 7, anchor, mode, body, follow_up=follow_up)
                assert canvas.comment_display_from_prompt(prompt) == display
                # An edit request in a thread follows the thread's earlier exchanges.
                assert canvas.comment_display_from_prompt(canvas.with_earlier_exchanges(prompt, [("why?", "Because.")])) == display
                # A message that quotes the prompt is the user's own text.
                assert canvas.comment_display_from_prompt("why so long?\n\n" + prompt) is None
        # Text that only begins like a comment is no comment.
        assert canvas.comment_display_from_prompt("Canvas comment (question) on a.canvas.tsx at revision 7.\nSelected element: <td>") is None
        assert canvas.comment_display_from_prompt("why is the loss so high?") is None
        # 0.4 MB of headers without an instruction took 5 s before the HTML was bounded.
        headers = "Canvas comment (question) on a at revision 1.\nSelected element: <td> (no data-canvas-id)\nElement HTML: x\n" * 4000
        started = time.monotonic()
        assert canvas.comment_display_from_prompt(headers) is None and canvas.comment_display_from_prompt(canvas.EARLIER_QUESTION + "\n" + headers) is None
        assert time.monotonic() - started < 2

    def test_a_turn_gets_the_threads_earlier_exchanges_before_its_prompt(self) -> None:
        assert canvas.with_earlier_exchanges("Request: fix it", []) == "Request: fix it"
        prompt = canvas.with_earlier_exchanges("Request: fix it", [("why?", "x" * (canvas.MAX_REPLY_CHARS + 5))])
        assert prompt.startswith("Earlier question in this comment thread:\nwhy?\n\nIts answer:\n" + "x" * canvas.MAX_REPLY_CHARS + "\n")
        assert prompt.endswith("\nRequest: fix it")

    def test_side_chat_reply_maps_each_exchange_status(self) -> None:
        assert canvas.side_chat_reply({"status": "running"}) == {"status": "running"}
        answered = {"status": "completed", "answer": "x" * (canvas.MAX_REPLY_CHARS + 5), "updated_at": "t1"}
        assert canvas.side_chat_reply(answered) == {"status": "done", "text": "x" * canvas.MAX_REPLY_CHARS, "finished_at": "t1"}
        assert canvas.side_chat_reply({"status": "cancelled", "updated_at": "t2"}) == {"status": "cancelled", "text": "", "finished_at": "t2"}
        # The server stopped during the answer.
        assert canvas.side_chat_reply({"status": "interrupted", "error": "side_question_interrupted", "updated_at": "t3"})["status"] == "stopped"
        failed = canvas.side_chat_reply({"status": "failed", "error": "side_question_http_503", "updated_at": "t4"})
        assert failed["status"] == "failed" and "side_question_http_503" in failed["text"]
        # The side chat's state is gone: the message does not stay running.
        assert canvas.side_chat_reply(None)["status"] == "failed"

    def test_save_source_refuses_a_stale_revision(self) -> None:
        revision = self.path.stat().st_mtime_ns
        with self.assertRaises(canvas.RevisionConflict) as caught:
            # A millisecond older: a real concurrent save, not rounding.
            canvas.save_source(self.path, "// mine", revision - 1_000_000)
        assert caught.exception.revision == revision
        assert self.path.read_text() == VALID_SOURCE
        # A JavaScript client echoes the revision as the nearest double: still the same revision.
        canvas.save_source(self.path, "// mine", int(json.loads(json.dumps(float(revision)))))
        assert self.path.read_text() == "// mine"
        with self.assertRaises(ValueError):
            canvas.save_source(self.path, "x" * (canvas.MAX_SOURCE_BYTES + 1), self.path.stat().st_mtime_ns)


class CanvasCommentRouteTests(unittest.TestCase):
    def setUp(self) -> None:
        from fastapi import FastAPI, HTTPException
        from fastapi.testclient import TestClient

        self.state_dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        directory = canvas.session_dir(self.state_dir, "sess_1")
        directory.mkdir(parents=True)
        self.path = directory / "report.canvas.tsx"
        self.path.write_text(VALID_SOURCE)
        self.events: list[dict] = []
        self.turns: list[tuple] = []
        self.refuse = False

        async def start_turn(session_id, prompt, display_prompt, capabilities):
            if self.refuse:
                raise HTTPException(status_code=409, detail="chat is archived")
            self.turns.append((session_id, prompt, display_prompt, capabilities))
            return {"queued": True, "queued_id": "q1"} if len(self.turns) == 1 else {"run_id": f"run_{len(self.turns)}"}

        app = FastAPI()
        canvas.register_canvas_routes(
            app, state_dir=self.state_dir, session_exists=lambda session_id: session_id == "sess_1",
            session_events=lambda session_id: iter(self.events), start_turn=start_turn,
        )
        self.client = TestClient(app)
        self.base = "/api/sessions/sess_1/canvases/report"

    def test_the_runtime_script_is_gzipped_for_a_client_that_accepts_it(self) -> None:
        plain = self.client.get("/api/canvas-runtime/vendor.js", headers={"Accept-Encoding": "identity"})
        packed = self.client.get("/api/canvas-runtime/vendor.js", headers={"Accept-Encoding": "gzip, br"})
        assert "content-encoding" not in plain.headers and plain.content == canvas.runtime_asset_bytes("vendor.js")
        # The client decodes the body; the wire carried the compressed bytes.
        assert packed.headers["content-encoding"] == "gzip" and packed.content == plain.content
        assert int(packed.headers["content-length"]) < len(plain.content) / 2
        assert packed.headers["vary"] == "Accept-Encoding"

    @needs_node
    def test_the_built_canvas_is_gzipped_for_a_client_that_accepts_it(self) -> None:
        plain = self.client.get(self.base, headers={"Accept-Encoding": "identity"})
        packed = self.client.get(self.base, headers={"Accept-Encoding": "gzip, br"})
        assert plain.status_code == 200 and "content-encoding" not in plain.headers
        assert "CanvasModule" in plain.json()["javascript"]
        # The client decodes the body; the wire carried the compressed bytes.
        assert packed.headers["content-encoding"] == "gzip" and packed.json() == plain.json()
        assert int(packed.headers["content-length"]) < len(plain.content) / 2
        saved = self.client.put(f"{self.base}/source", headers={"Accept-Encoding": "gzip"},
                                json={"source": VALID_SOURCE, "base_revision": plain.json()["revision"]})
        assert saved.status_code == 200 and saved.headers["content-encoding"] == "gzip"
        assert saved.json()["javascript"] == plain.json()["javascript"]

    @needs_node
    def test_a_client_reads_the_record_without_its_source_and_the_source_on_its_own(self) -> None:
        full = self.client.get(self.base).json()
        without_source = self.client.get(self.base, params={"source": "false"}).json()
        assert without_source == {key: value for key, value in full.items() if key != "source"}
        assert full["source"] == VALID_SOURCE and full["size"] == self.path.stat().st_size
        # The source read does not compile.
        with patch.object(canvas, "compile_source", lambda *_a, **_k: self.fail("compiled for a source read")):
            self.path.write_text(VALID_SOURCE + "// edited\n")
            source = self.client.get(f"{self.base}/source", headers={"Accept-Encoding": "gzip"})
        assert source.json() == {"source": VALID_SOURCE + "// edited\n", "revision": self.path.stat().st_mtime_ns}
        assert source.headers["content-encoding"] == "gzip"

    def test_thread_lifecycle(self) -> None:
        response = self.client.post(f"{self.base}/comments", json={"anchor": ANCHOR, "mode": "ask", "body": "why?", "revision": 5, "client_capabilities": ["claude_sdk_interactive_v1"]})
        assert response.status_code == 200, response.text
        thread = response.json()["thread"]
        assert thread["status"] == "open" and thread["anchor"]["canvas_id"] == "summary"
        assert thread["messages"][0]["turn"] == {"run_id": None, "queued_id": "q1"}
        assert thread["messages"][0]["reply"] == {"status": "queued"}
        session_id, prompt, display_prompt, capabilities = self.turns[0]
        assert session_id == "sess_1" and "Question: why?" in prompt and display_prompt.endswith("summary · loss 2.41: why?")
        assert capabilities == ["claude_sdk_interactive_v1"]

        self.events[:] = [
            {"type": "turn_started", "run_id": "run_9", "queued_id": "q1"},
            {"type": "turn_finished", "run_id": "run_9", "exit_code": 0, "result_text": "Because.", "ts": "t"},
        ]
        listed = self.client.get(f"{self.base}/comments").json()["threads"]
        assert listed[0]["messages"][0]["reply"] == {"status": "done", "text": "Because.", "finished_at": "t"}
        # Stored: the answer survives the event log going away (rewind, compaction).
        self.events.clear()
        assert self.client.get(f"{self.base}/comments").json()["threads"][0]["messages"][0]["reply"]["text"] == "Because."

        resolved = self.client.patch(f"{self.base}/comments/{thread['id']}", json={"status": "resolved"}).json()["thread"]
        assert resolved["status"] == "resolved"
        followed = self.client.post(f"{self.base}/comments/{thread['id']}/messages", json={"mode": "edit", "body": "fix it", "revision": 6}).json()["thread"]
        assert followed["status"] == "open" and len(followed["messages"]) == 2
        assert "continues an earlier comment thread" in self.turns[1][1]
        assert followed["messages"][1]["turn"]["run_id"] == "run_2"

        assert self.client.delete(f"{self.base}/comments/{thread['id']}").status_code == 200
        assert self.client.get(f"{self.base}/comments").json()["threads"] == []

    def test_refused_turn_stores_nothing_and_bad_input_is_rejected(self) -> None:
        self.refuse = True
        response = self.client.post(f"{self.base}/comments", json={"anchor": ANCHOR, "mode": "ask", "body": "why?", "revision": 5})
        assert response.status_code == 409
        assert self.client.get(f"{self.base}/comments").json()["threads"] == []
        self.refuse = False
        assert self.client.post(f"{self.base}/comments", json={"anchor": ANCHOR, "mode": "rewrite", "body": "x", "revision": 5}).status_code == 400
        assert self.client.post(f"{self.base}/comments", json={"anchor": {"tag": "<b>"}, "mode": "ask", "body": "x", "revision": 5}).status_code == 400
        assert self.client.patch(f"{self.base}/comments/cmt_missing", json={"status": "resolved"}).status_code == 404
        assert self.turns == []

    def test_source_save_detects_a_concurrent_edit(self) -> None:
        revision = self.path.stat().st_mtime_ns
        with patch.object(canvas, "build", lambda path: {"source": path.read_text(), "revision": path.stat().st_mtime_ns}):
            conflict = self.client.put(f"{self.base}/source", json={"source": "// mine", "base_revision": revision - 1_000_000})
            assert conflict.status_code == 409 and "changed since it was opened" in conflict.json()["detail"]
            saved = self.client.put(f"{self.base}/source", json={"source": "// mine", "base_revision": revision})
        assert saved.status_code == 200 and saved.json()["source"] == "// mine"
        assert self.client.put(f"{self.base}/source", json={"source": 3, "base_revision": revision}).status_code == 400


class CanvasCommentSideChatTests(unittest.IsolatedAsyncioTestCase):
    """Canvas comments through the real side chat store, with a fake Codex fork that answers when released."""

    async def asyncSetUp(self) -> None:
        import httpx
        from fastapi import FastAPI

        import side_questions as side

        self.state_dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        directory = canvas.session_dir(self.state_dir, "sess_1")
        directory.mkdir(parents=True)
        self.path = directory / "report.canvas.tsx"
        self.path.write_text(VALID_SOURCE)
        self.turns: list[str] = []
        self.asked: list[tuple[str, list]] = []
        self.release: dict[str, asyncio.Event] = {}
        self.stopped: list[str] = []
        self.closed = 0
        self.notices: list[str] = []
        self.available = lambda: True
        test = self

        class Fork:
            async def ask(self, question, *, history, on_step):
                body = re.split("(?:Question|Request): ", question)[-1]
                if body == "check report":
                    await on_step({"id": "intro", "kind": "message", "status": "completed", "title": "Checking"})
                    tool = {"id": "tool", "kind": "command", "title": "canvas check"}
                    await on_step({**tool, "status": "running"})
                test.asked.append((body, history))
                try:
                    await test.release.setdefault(body, asyncio.Event()).wait()
                except asyncio.CancelledError:
                    test.stopped.append(body)
                    raise
                if body == "check report":
                    await on_step({**tool, "status": "completed", "output": "OK"})
                return {"answer": "answer to " + body, "backend": "codex", "context_note": "native"}

            async def close(self):
                test.closed += 1

        async def factory(session, **options):
            return Fork()

        async def notify(session_id, event):
            self.notices.append(session_id)

        async def start_turn(session_id, prompt, display_prompt, capabilities):
            self.turns.append(prompt)
            return {"run_id": f"run_{len(self.turns)}"}

        self.runtime = side.SideQuestions(comment_storage_path=self.state_dir / "comments.sqlite3", comment_factory=factory,
                                           comment_notify=notify)
        self.addAsyncCleanup(self.runtime.close)
        app = FastAPI()
        canvas.register_canvas_routes(
            app, state_dir=self.state_dir, session_exists=lambda session_id: session_id == "sess_1",
            session_events=lambda session_id: iter(()), start_turn=start_turn,
            side_chats=self.runtime.comment_chats, side_chat_available=lambda session_id, prompt: self.available(),
        )
        self.client = httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test")
        self.addAsyncCleanup(self.client.aclose)
        self.base = "/api/sessions/sess_1/canvases/report"

    async def comment(self, body: str, *, thread: str | None = None, **fields):
        url = f"{self.base}/comments/{thread}/messages" if thread else f"{self.base}/comments"
        return await self.client.post(url, json={"anchor": ANCHOR, "mode": "ask", "body": body, "revision": 5, "side_chat": True, **fields})

    async def replies(self) -> list[list[dict]]:
        threads = (await self.client.get(f"{self.base}/comments")).json()["threads"]
        return [[message["reply"] for message in thread["messages"]] for thread in threads]

    async def until(self, reached) -> None:
        for _ in range(500):
            if reached():
                return
            await asyncio.sleep(0.01)
        self.fail("condition not reached in 5 s")

    async def test_questions_of_two_threads_run_at_the_same_time_beside_the_chat(self) -> None:
        first = (await self.comment("why?")).json()["thread"]
        await self.comment("how?")
        assert first["messages"][0]["turn"] is None and first["messages"][0]["side_chat"] is True
        assert first["messages"][0]["reply"] == {"status": "running"}
        # Both forks hold their question before either answers; the chat got no turn.
        await self.until(lambda: len(self.asked) == 2)
        assert self.turns == [] and self.runtime.active_session_ids() == {"sess_1"}
        assert await self.replies() == [[{"status": "running"}], [{"status": "running"}]]
        self.release["how?"].set()
        await self.until(lambda: self.closed == 1)
        answered = await self.replies()
        assert answered[0] == [{"status": "running"}]
        assert (answered[1][0]["status"], answered[1][0]["text"]) == ("done", "answer to how?")
        self.release["why?"].set()
        # Each thread's fork ends with its answer, and each change told the chat's clients.
        await self.until(lambda: self.closed == 2)
        assert self.runtime.active_session_ids() == set() and set(self.notices) == {"sess_1"} and len(self.notices) >= 4
        assert [reply[0]["status"] for reply in await self.replies()] == ["done", "done"]
        # Stored beside the canvas: the answers outlive the side chats.
        self.runtime.delete_history("sess_1")
        assert [reply[0]["text"] for reply in await self.replies()] == ["answer to why?", "answer to how?"]

    async def test_activity_stays_with_its_reply_while_running_and_after_the_side_chat_is_gone(self) -> None:
        thread = (await self.comment("why?")).json()["thread"]["id"]
        await self.until(lambda: "why?" in self.release)
        self.release["why?"].set()
        await self.until(lambda: self.closed == 1)
        before = len(self.notices)
        await self.comment("check report", thread=thread, mode="edit")
        await self.until(lambda: "check report" in self.release)
        assert len(self.notices) > before + 1
        first, live = (await self.replies())[0]
        assert "steps" not in first and live["status"] == "running"
        assert [(s["id"], s["status"]) for s in live["steps"]] == [("intro", "completed"), ("tool", "running")]
        self.release["check report"].set()
        await self.until(lambda: self.closed == 2)
        final = (await self.replies())[0][1]
        assert final["status"] == "done" and final["text"] == "answer to check report"
        assert len(final["steps"]) == 2 and final["steps"][1]["output"] == "OK"
        self.runtime.delete_history("sess_1")
        assert (await self.replies())[0] == [first, final]

    async def test_a_follow_up_is_refused_while_the_thread_answers_then_continues_its_side_chat(self) -> None:
        thread = (await self.comment("why?")).json()["thread"]["id"]
        await self.until(lambda: len(self.asked) == 1)
        busy = await self.comment("and then?", thread=thread)
        assert busy.status_code == 409 and busy.json()["detail"].startswith("This thread is still answering")
        self.release["why?"].set()
        await self.until(lambda: self.closed == 1)
        followed = await self.comment("and then?", thread=thread)
        assert followed.status_code == 200 and len(followed.json()["thread"]["messages"]) == 2
        await self.until(lambda: len(self.asked) == 2)
        body, history = self.asked[1]
        # The handle is offered the thread's earlier exchange, and no other thread's.
        assert body == "and then?" and [item["response"] for item in history] == ["answer to why?"]
        assert "Question: why?" in history[0]["question"]
        self.release["and then?"].set()
        await self.until(lambda: self.closed == 2)
        assert [reply["status"] for reply in (await self.replies())[0]] == ["done", "done"]
        # The chat saw neither exchange: an edit request that starts a turn tells it both.
        self.available = lambda: False
        assert (await self.comment("do that", thread=thread, mode="edit")).status_code == 200
        assert self.turns[0].startswith(
            "Earlier question in this comment thread:\nwhy?\n\nIts answer:\nanswer to why?\n\n"
            "Earlier question in this comment thread:\nand then?\n\nIts answer:\nanswer to and then?\n\nCanvas comment (edit request)")
        # That turn told the chat: the thread's next edit request does not repeat them.
        assert (await self.comment("and that", thread=thread, mode="edit")).status_code == 200
        assert self.turns[1].startswith("Canvas comment (edit request)")

    async def test_an_edit_request_is_answered_in_its_threads_side_chat_while_a_question_runs(self) -> None:
        edit = (await self.comment("fix it", mode="edit")).json()["thread"]
        await self.comment("why?")
        assert edit["messages"][0]["turn"] is None and edit["messages"][0]["side_chat"] is True
        # Both forks hold their comment before either answers; the chat got no turn.
        await self.until(lambda: len(self.asked) == 2)
        assert self.turns == [] and await self.replies() == [[{"status": "running"}], [{"status": "running"}]]
        # One message per thread at a time, for an edit request too.
        assert (await self.comment("and that", thread=edit["id"], mode="edit")).status_code == 409
        notices = len(self.notices)
        self.release["fix it"].set()
        await self.until(lambda: self.closed == 1)
        # The fork's summary is the reply, and its end told the chat's clients, which read the canvas again.
        assert (await self.replies())[0][0]["text"] == "answer to fix it" and len(self.notices) > notices
        # The thread's next edit request is offered the earlier one and its summary.
        assert (await self.comment("and that", thread=edit["id"], mode="edit")).status_code == 200
        await self.until(lambda: len(self.asked) == 3)
        assert self.asked[2][0] == "and that" and [item["response"] for item in self.asked[2][1]] == ["answer to fix it"]
        assert self.turns == []

    async def test_a_client_or_provider_without_side_chats_starts_a_chat_turn(self) -> None:
        # A client that does not refresh on the side chat's notice.
        await self.comment("why?", side_chat=False)
        await self.comment("fix it", mode="edit", side_chat=False)
        # A chat that no copy can answer for, such as one whose native conversation has not started.
        self.available = lambda: False
        await self.comment("how?")
        edit = (await self.comment("fix that", mode="edit")).json()["thread"]["messages"][0]
        assert edit["turn"] == {"run_id": "run_4", "queued_id": None} and "side_chat" not in edit
        assert len(self.turns) == 4 and self.asked == [] and self.notices == []
        assert not any(prompt.startswith("Earlier question") for prompt in self.turns)

    async def test_a_question_admitted_while_its_thread_is_deleted_is_stopped(self) -> None:
        thread = (await self.comment("why?")).json()["thread"]["id"]
        self.release["why?"].set()
        await self.until(lambda: self.closed == 1)
        # The delete lands after the follow-up read the thread and before its question is stored:
        # the availability check runs between the two, and here it empties the comments file.
        self.available = lambda: canvas.write_comments(self.path, []) or True
        assert (await self.comment("and then?", thread=thread)).status_code == 404
        # The question is stopped before or after the fork received it.
        await self.until(lambda: self.runtime.active_session_ids() == set())
        assert self.asked[1:] in ([], [("and then?", self.asked[-1][1])]) and self.stopped in ([], ["and then?"])
        assert (await self.replies()) == []

    async def test_deleting_a_thread_stops_its_running_answer(self) -> None:
        thread = (await self.comment("why?")).json()["thread"]["id"]
        other = (await self.comment("how?")).json()["thread"]["id"]
        await self.until(lambda: len(self.asked) == 2)
        assert (await self.client.delete(f"{self.base}/comments/{thread}")).status_code == 200
        # The stopped answer and the cleared side chat each close the fork.
        assert self.stopped == ["why?"] and self.closed == 2
        threads = (await self.client.get(f"{self.base}/comments")).json()["threads"]
        assert [(item["id"], item["messages"][0]["reply"]) for item in threads] == [(other, {"status": "running"})]


if __name__ == "__main__":
    unittest.main()
