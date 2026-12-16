import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { create } from 'zustand'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
globalThis.requestAnimationFrame ??= callback => setTimeout(() => callback(Date.now()), 0)
globalThis.cancelAnimationFrame ??= clearTimeout
const store = create(() => ({}))
const fixture = { store, os: 'ios', alerts: [], reads: [], sends: [], selections: [], routeReads: [], revokes: [], skips: [], width: 390, scheme: 'dark', client: { isValidated: true, validationRevision: 1 } }
globalThis.__teamComposerFixture = fixture
const mocks = {
  'react-native': `import { createElement } from 'react'; const fixture=globalThis.__teamComposerFixture;
    export const View='View', Text='Text', ScrollView='ScrollView', ActivityIndicator='ActivityIndicator';
    export const Pressable = props => createElement('Pressable', props, typeof props.children === 'function' ? props.children({pressed:false}) : props.children);
    export const Modal = ({visible=true,...props}) => visible ? createElement('Modal',props) : null;
    export const FlatList = ({data=[],renderItem,ListEmptyComponent,ListFooterComponent,...props}) => createElement('FlatList',props,data.length ? data.map((item,index) => createElement('ListItem',{key:item.id||index},renderItem({item,index}))) : typeof ListEmptyComponent === 'function' ? createElement(ListEmptyComponent) : ListEmptyComponent, ListFooterComponent);
    export const StyleSheet={create:value=>value,hairlineWidth:0.5,absoluteFill:{},flatten:value=>Object.assign({},...[value].flat(Infinity).filter(Boolean))};
    export const Platform={get OS(){return fixture.os},select:choices=>choices[fixture.os]??choices.default};
    export const useColorScheme=()=>fixture.scheme; export const useWindowDimensions=()=>({width:fixture.width,height:844,scale:3,fontScale:1});
    export const Alert={alert:(...args)=>fixture.alerts.push(args)};`,
  'react-native-safe-area-context': `export const SafeAreaView='SafeAreaView'; export const useSafeAreaInsets=()=>({top:0,bottom:0,left:0,right:0});`,
  'react-native-keyboard-controller': `export const KeyboardAvoidingView='KeyboardAvoidingView'; export const KeyboardController={async dismiss(){},isVisible:()=>false}; export const useGenericKeyboardHandler=()=>{}; export const useReanimatedKeyboardAnimation=()=>({height:{value:0},progress:{value:0}});`,
  'expo-image': `export const Image='Image';`,
  'expo-document-picker': `export async function getDocumentAsync(){return {canceled:true}}`,
  'expo-image-picker': `export async function launchImageLibraryAsync(){return {canceled:true}}`,
  '@expo/ui/community/menu': `export const MenuView='MenuView';`,
  'lucide-react-native': `export const AlertCircle='AlertCircle', ArrowDown='ArrowDown', ArrowUp='ArrowUp', Check='Check', ChevronDown='ChevronDown', ChevronRight='ChevronRight', CornerDownRight='CornerDownRight', File='File', Goal='Goal', Mail='Mail', MessageCircleMore='MessageCircleMore', MessageSquarePlus='MessageSquarePlus', MessageSquareShare='MessageSquareShare', Paperclip='Paperclip', Pencil='Pencil', Search='Search', Send='Send', Square='Square', Trash2='Trash2', X='X', Server='Server', RefreshCw='RefreshCw';`,
  '../store/useAppStore': `export const useAppStore=globalThis.__teamComposerFixture.store; export const client=globalThis.__teamComposerFixture.client; export const attachmentImageSource=(connection, sessionId, fileId)=>({ uri: connection.fileURL(sessionId, fileId), headers: connection.authHeaders(), cacheKey: 'local-server/' + sessionId + '/' + fileId }); export const capturedConnectionIsCurrent=(connection, profileId, generation)=>{ const state=useAppStore.getState(); return client===connection && connection.isValidated && state.activeProfileId===profileId && state.profileGeneration===generation && state.connected && !state.connecting && !state.switchingProfileId };`,
  '../lib/analytics': `export function trackEvent(){}`,
  '../lib/app-keyboard': `export async function dismissAppKeyboard(){}`,
  './AppText': `import {forwardRef,createElement} from 'react'; export const Text='Text'; export const TextInput=forwardRef((props,ref)=>createElement('TextInput',{...props,ref}));`,
  './BackendMark': `export const BackendMark='BackendMark';`,
  './CodexGoalBar': `import { createElement } from 'react'; export const CodexGoalBar=()=>null, CodexGoalEditorSheet=({visible})=>visible ? createElement('CodexGoalEditorSheet',{testID:'codex-goal-editor-sheet'}) : null;`,
  './ClaudeGoalBar': `export const ClaudeGoalBar=()=>null;`,
  './CursorGoalBar': `import { createElement } from 'react'; export const CursorGoalBar=()=>null, CursorGoalEditorSheet=({visible})=>visible ? createElement('CursorGoalEditorSheet',{testID:'cursor-goal-editor-sheet'}) : null;`,
  './AntigravityGoalBar': `import { createElement } from 'react'; export const AntigravityGoalBar=()=>null, AntigravityGoalControls=({open})=>open ? createElement('AntigravityGoalEditorSheet',{testID:'antigravity-goal-editor-sheet'}) : null;`,
  './WorkingDirectoryPicker': `export const WorkingDirectoryPicker=({chipVisible,trailing})=>chipVisible ? trailing ?? null : null;`,
  './SideChatSheet': `export const SideChatButton=()=>null, SideChatSheet=()=>null;`,
  './TextPromptDialog': `export const useTextPrompt=()=>({promptText:async options=>{globalThis.__teamComposerFixture.prompts?.push(options);return null},textPromptDialog:null});`,
  './CodexRuntimeContext': `export const useCodexRuntime=()=>({refresh:async()=>{},...(globalThis.__teamComposerFixture.codexRuntime??{})});`,
  './ClaudeRuntimeContext': `export const useClaudeRuntime=()=>({refresh:async()=>{},...(globalThis.__teamComposerFixture.claudeRuntime??{})});`,
  './CursorRuntimeContext': `export const useCursorRuntime=()=>({refresh:async()=>{},...(globalThis.__teamComposerFixture.cursorRuntime??{})});`,
  './FullscreenImageViewer': `export const FullscreenViewerCloseButton='FullscreenViewerCloseButton', SwipeDismissImage='SwipeDismissImage';`,
}
const outfile = path.resolve('build/tmp', `team-composer-tests-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  stdin: { contents: `export { Composer, ChatTargetPicker, QueueShelf, useCrossServerTargets } from './src/components/Composer'; export { NewAgentSheet } from './src/components/NewAgentSheet'; export { TeamTargetPicker } from './src/components/TeamTargetPicker'; export { dark, light } from './src/theme';`, resolveDir: process.cwd(), loader: 'ts' },
  outfile, bundle: true, format: 'esm', platform: 'node', packages: 'external', jsx: 'automatic', logLevel: 'silent', loader: { '.png': 'dataurl' },
  plugins: [{ name: 'team-composer-native-hosts', setup(context) {
    context.onResolve({ filter: /.*/ }, args => args.path === 'react' ? { path: args.path, external: true }
      : mocks[args.path] ? { path: args.path, namespace: 'team-composer-mock' } : undefined)
    context.onLoad({ filter: /.*/, namespace: 'team-composer-mock' }, args => ({ contents: mocks[args.path], loader: 'js' }))
  } }],
})
after(async () => { await unlink(outfile); delete globalThis.__teamComposerFixture })
const { Composer, ChatTargetPicker: ChatTargetPickerView, NewAgentSheet, QueueShelf, TeamTargetPicker, dark, light, useCrossServerTargets } = await import(pathToFileURL(outfile).href)
// The picker as the composer mounts it: the composer reads the hub's list for it.
const ChatTargetPicker = props => React.createElement(ChatTargetPickerView, { ...props, crossServer: useCrossServerTargets(props.visible, props.sourceSessionId) })

function health() { return { ok: true, server_identity: 'local-server', server_instance_id: 'instance', capabilities: {
  agent_team_messages_v1: { available: true, version: 1, mention_sigil: '@@', send_requires_mention: true },
  team_hub_v1: { available: true, version: 1, server_session_base_path: '/api/team-hub-server', hub_id: 'hub' },
} } }
function reset(patch = {}) {
  fixture.alerts.length=0; fixture.reads.length=0; fixture.sends.length=0; fixture.selections.length=0; fixture.client.isValidated=true; fixture.client.validationRevision=1
  fixture.routeReads.length=0;fixture.revokes.length=0;fixture.skips.length=0;fixture.width=390;fixture.scheme='dark'
  fixture.client.teamNetworkGet = async (base, endpoint) => {
    fixture.reads.push([base,endpoint])
    if (endpoint === '/v1/health') return {hub_id:'hub',capabilities:{team_messages_v1:{available:true,version:1}}}
    if (endpoint === '/v1/server-session') return {principal:{id:'local-node',kind:'node'},teams:[{id:'team',display_name:'My team',status:'active'}]}
    if (endpoint.startsWith('/v1/teams/team/network')) return {network:{id:'team',hub_id:'hub'},servers:[{id:'remote-node',server_identity:'remote-server',display_name:'Mac Studio',recipient_display_name:'Mac Studio',owned_by_caller:false,status:'active'}],has_more:false}
    throw new Error(`Unexpected team endpoint: ${endpoint}`)
  }
  store.setState({
    activeProfileId:'profile',profileGeneration:1,selectedSessionId:'chat',connected:true,connecting:false,switchingProfileId:null,workspaceAdopting:false,
    health:health(),sessions:[{id:'chat',title:'Mobile',backend:'codex'}],snapshots:{},runtime:null,profiles:[],
    drafts:{chat:''},editingTurn:{},uploads:{},uploadPending:{},uploadFailed:{},queuedRunStatus:{},chatReferencesBySession:{},teamReferencesBySession:{},
    // The picker calls rememberRemoteChatTitles on the hub chat list before showing it; without
    // the method the request rejects silently and no remote row appears.
    rememberRemoteChatTitles(){},
    activeSessionIds:new Set(),sendingSessionIds:new Set(),stoppingSessionIds:new Set(),rewindingSessionIds:new Set(),turnAdmissionTokens:{},
    agentRoutesBySession:{},agentRouteErrorsBySession:{},agentRouteLoadingSessionIds:new Set(),revokingAgentRouteIds:new Set(),skippingQueuedDeliveryIds:new Set(),pendingQueuedRunIds:new Set(),
    refreshAgentRoutes:async(...args)=>{fixture.routeReads.push(args);return store.getState().agentRoutesBySession[args[0]]??null},
    revokeAgentRoute:async(...args)=>{fixture.revokes.push(args);return true},
    skipQueuedDelivery:async(...args)=>{fixture.skips.push(args);return true},
    setSessionDraft:(id,text)=>store.setState(state=>({drafts:{...state.drafts,[id]:text}})),
    setChatReferencesForSession:(id,references)=>store.setState(state=>({chatReferencesBySession:{...state.chatReferencesBySession,[id]:references}})),
    setTeamReferencesForSession:(id,references)=>store.setState(state=>({teamReferencesBySession:{...state.teamReferencesBySession,[id]:references}})),
    beginTurnAdmission:id=>{if(store.getState().turnAdmissionTokens[id])return null;store.setState(state=>({turnAdmissionTokens:{...state.turnAdmissionTokens,[id]:'admitted'}}));return 'admitted'},
    endTurnAdmission:id=>store.setState(state=>({turnAdmissionTokens:{...state.turnAdmissionTokens,[id]:undefined}})),
    sendPrompt:async(...args)=>{fixture.sends.push(args);return true},
    ...patch,
  },true)
}
async function render() {
  let renderer
  await act(async()=>{renderer=TestRenderer.create(React.createElement(Composer,{sessionId:'chat',keyboardVisible:true,onSent(){},onOpenMcp(){}}),{createNodeMock:()=>({focus(){},clear(){},setNativeProps(){},setSelection(start,end){fixture.selections.push([start,end])}})})})
  return renderer
}
const byID=(renderer,id)=>renderer.root.findAll(node=>typeof node.type==='string'&&node.props.testID===id)
const texts=renderer=>renderer.root.findAllByType('Text').map(node=>node.children.filter(child=>typeof child==='string').join('')).join('\n')
const type=async(renderer,value)=>act(async()=>byID(renderer,'chat-composer-input')[0].props.onChangeText(value))

test('composer native-host harness keeps ordinary draft typing local without team discovery',async()=>{
  reset()
  const renderer=await render()
  try{
    await type(renderer,'Ordinary message.')
    assert.equal(store.getState().drafts.chat,'Ordinary message.')
    assert.deepEqual(fixture.reads,[])
    assert.equal(renderer.root.findAllByType('Modal').length,0)
  }finally{await act(async()=>renderer.unmount())}
})

const deferred=()=>{let resolve,reject;const promise=new Promise((yes,no)=>{resolve=yes;reject=no});return {promise,resolve,reject}}
const click=async(renderer,id)=>act(async()=>byID(renderer,id)[0].props.onPress())

test('the chat picker uses the retained Codex endpoint for labels, locks and model-specific reasoning', async t => {
  const edits = []
  const catalog = {
    configured: true, available: true, model: 'own',
    models: [{ value: 'own', label: 'Original' }, { value: 'quick', label: 'Quick' }, { value: 'plain', label: 'Plain' }, { value: 'bad', label: 'Bad' }],
    model_efforts: { own: [{ value: 'high', label: 'Detailed' }], quick: [{ value: 'low', label: 'Low' }] },
    model_capabilities: { bad: { compatibility: 'unsupported' } },
  }
  reset({
    health: { capabilities: { codex_provider_v1: { per_chat: true, per_chat_models: true } } },
    sessions: [{ id: 'chat', backend: 'codex', codex_provider: 'custom', codex_provider_catalog: catalog, effort: 'high' }],
    runtime: { backends: { codex: {
      default_model: 'account', models: [{ value: 'account', label: 'Account' }], efforts: [{ value: 'ultra', label: 'Ultra' }],
      custom_provider: { ...catalog, models: [{ value: 'new', label: 'Replacement' }] },
    } } },
    updateSession: async (...args) => { edits.push(args); return true },
  })
  const renderer = await render()
  t.after(() => act(() => renderer.unmount()))
  assert.match(texts(renderer), /Original · Detailed/)
  await click(renderer, 'chat-runtime-chip')
  assert.doesNotMatch(texts(renderer), /Account|Replacement|Ultra/)
  assert.equal(byID(renderer, 'composer-runtime-model-bad')[0].props.disabled, true)
  assert.equal(byID(renderer, 'composer-runtime-effort-high')[0].props.accessibilityState.selected, true)
  await click(renderer, 'composer-runtime-model-quick')
  await act(async () => store.setState({ runtime: null }))
  await click(renderer, 'chat-runtime-chip')
  await click(renderer, 'composer-runtime-model-plain')
  assert.deepEqual(edits, [['chat', { model: 'quick', effort: 'low' }, 1], ['chat', { model: 'plain', effort: null }, 1]])
})

test('an existing OpenCode chat offers its own models and never sends a reasoning pick', async t => {
  const edits = []
  reset({
    health: { capabilities: { opencode_backend: { available: true, version: 1 } } },
    sessions: [{ id: 'chat', backend: 'opencode', model: 'vendor/a', effort: 'high', backend_locked: true }],
    runtime: { backends: { opencode: { available: true, models: [{ value: 'vendor/a', label: 'Model A' }, { value: 'vendor/b', label: 'Model B' }], efforts: [] } } },
    updateSession: async (_id, patch) => { edits.push(patch); return true },
  })
  const renderer = await render()
  t.after(() => act(() => renderer.unmount()))
  assert.match(byID(renderer, 'chat-runtime-menu')[0].props.accessibilityLabel, /OpenCode/)
  assert.doesNotMatch(texts(renderer), /· high/)
  await click(renderer, 'chat-runtime-chip')
  assert.equal(byID(renderer, 'composer-runtime-effort-default').length, 0)
  await click(renderer, 'composer-runtime-model-vendor/b')
  assert.deepEqual(edits, [{ model: 'vendor/b', effort: null }])
})

const recipient=renderer=>renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Reference Mac Studio in My team')
async function renderPicker(overrides={}){
  let renderer
  const props={visible:true,query:'',sourceSessionId:'chat',referenceLimitReached:false,onQueryChange(){},onSelect(value){fixture.selected=value;return true},onClose(){},onDidDismiss(){},...overrides}
  await act(async()=>{renderer=TestRenderer.create(React.createElement(TeamTargetPicker,props))})
  return {renderer,props}
}

test('recipient picker uses approved proxy, displays destination and search, and accepts only one repeated tap',async()=>{
  reset();let selections=0
  const {renderer,props}=await renderPicker({onSelect(value){fixture.selected=value;selections++;return true}})
  try{
    assert.equal(fixture.reads.length,3)
    assert.ok(fixture.reads.every(([base])=>base==='/api/team-hub-server'))
    assert.match(texts(renderer),/Mac Studio/)
    assert.match(texts(renderer),/Server inbox/)
    assert.ok(recipient(renderer))
    await act(async()=>renderer.update(React.createElement(TeamTargetPicker,{...props,query:'not a server'})))
    assert.equal(recipient(renderer),undefined)
    assert.match(texts(renderer),/No matching/)
    assert.equal(fixture.reads.length,3,'Search is local, not a network request per keystroke')
    await act(async()=>renderer.update(React.createElement(TeamTargetPicker,props)))
    await act(async()=>{const select=recipient(renderer).props.onPress;select();select()})
    assert.equal(selections,1)
    assert.deepEqual(fixture.selected.target,{kind:'recipient',recipient_kind:'server',team_id:'team',target_id:'remote-node',display_name_snapshot:'Mac Studio'})
  }finally{await act(async()=>renderer.unmount())}
})

test('slow recipient discovery is visible and failed discovery has a working Retry',async()=>{
  reset()
  const initial=fixture.client.teamNetworkGet, pending=deferred()
  fixture.client.teamNetworkGet=(base,endpoint)=>endpoint==='/v1/health'?pending.promise:initial(base,endpoint)
  const {renderer}=await renderPicker()
  try{
    assert.equal(byID(renderer,'team-target-loading').length,1)
    assert.equal(recipient(renderer),undefined)
    await act(async()=>pending.reject(new Error('Network unavailable')))
    assert.equal(byID(renderer,'team-target-loading').length,0)
    assert.match(texts(renderer),/Network unavailable/)
    fixture.client.teamNetworkGet=initial
    await click(renderer,'team-target-retry')
    assert.equal(byID(renderer,'team-target-error').length,0)
    assert.ok(recipient(renderer))
  }finally{await act(async()=>renderer.unmount())}
})

test('offline and unsupported servers show an explanation without any target request',async()=>{
  for(const patch of [{connected:false},{health:{ok:true}}]){
    reset(patch)
    const {renderer}=await renderPicker()
    try{
      assert.deepEqual(fixture.reads,[])
      assert.equal(byID(renderer,'team-target-error').length,1)
      assert.equal(recipient(renderer),undefined)
      assert.ok(byID(renderer,'team-target-picker-close').length)
    }finally{await act(async()=>renderer.unmount())}
  }
})

test('switching connection ignores stale recipient results without clearing the new loading state',async()=>{
  reset()
  const initial=fixture.client.teamNetworkGet, old=deferred(), fresh=deferred()
  let reads=0
  fixture.client.teamNetworkGet=(base,endpoint)=>endpoint==='/v1/health'?(++reads===1?old.promise:fresh.promise):initial(base,endpoint)
  const {renderer}=await renderPicker()
  try{
    await act(async()=>store.setState({profileGeneration:2}))
    assert.equal(reads,2)
    await act(async()=>old.reject(new Error('Old connection failed')))
    assert.equal(byID(renderer,'team-target-loading').length,1)
    assert.equal(byID(renderer,'team-target-error').length,0)
    await act(async()=>fresh.resolve({hub_id:'hub',capabilities:{team_messages_v1:{available:true,version:1}}}))
    assert.ok(recipient(renderer))
  }finally{await act(async()=>renderer.unmount())}
})

test('changed Hub identity cannot populate a recipient picker',async()=>{
  reset()
  const initial=fixture.client.teamNetworkGet
  fixture.client.teamNetworkGet=(base,endpoint)=>endpoint==='/v1/health'?Promise.resolve({hub_id:'other-hub',capabilities:{team_messages_v1:{available:true,version:1}}}):initial(base,endpoint)
  const {renderer}=await renderPicker()
  try{
    assert.match(texts(renderer),/different Hub identity/)
    assert.equal(recipient(renderer),undefined)
  }finally{await act(async()=>renderer.unmount())}
})

test('same-profile validation refresh reloads recipients and keeps late old results fenced',async()=>{
  reset()
  const initial=fixture.client.teamNetworkGet, old=deferred(), fresh=deferred()
  let reads=0
  fixture.client.teamNetworkGet=(base,endpoint)=>endpoint==='/v1/health'?(++reads===1?old.promise:fresh.promise):initial(base,endpoint)
  const {renderer}=await renderPicker()
  try{
    await act(async()=>{fixture.client.validationRevision++;store.setState({health:health()})})
    assert.equal(reads,2)
    await act(async()=>old.reject(new Error('Old validation expired')))
    assert.equal(byID(renderer,'team-target-loading').length,1)
    await act(async()=>fresh.resolve({hub_id:'hub',capabilities:{team_messages_v1:{available:true,version:1}}}))
    assert.ok(recipient(renderer))
  }finally{await act(async()=>renderer.unmount())}
})

test('typing @@ opens the server picker, selection creates exact draft spans, and Send receives structured recipient',async()=>{
  reset()
  const renderer=await render()
  try{
    await type(renderer,'@')
    await type(renderer,'@@')
    assert.match(texts(renderer),/Team Network recipient/)
    assert.equal(renderer.root.findAllByType('Modal').length,1)
    assert.ok(recipient(renderer))
    await act(async()=>{const select=recipient(renderer).props.onPress;select();select()})
    assert.equal(store.getState().drafts.chat,'@@Mac Studio ')
    const references=store.getState().teamReferencesBySession.chat
    assert.deepEqual(references,[{kind:'recipient',recipient_kind:'server',team_id:'team',target_id:'remote-node',display_name_snapshot:'Mac Studio',source_text_start:0,source_text_end:12,grant_intent:true}])
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[])
    assert.equal(byID(renderer,'composer-team-references').length,1)
    assert.equal(renderer.root.findAllByType('Modal').length,0)
    await type(renderer,'@@Mac Studio Please check the renderer.')
    await click(renderer,'chat-send')
    assert.equal(fixture.sends.length,1)
    assert.deepEqual(fixture.sends[0][3].teamReferences,references)
    assert.equal(fixture.sends[0][3].admittedDraft,'@@Mac Studio Please check the renderer.')
    assert.deepEqual(fixture.sends[0][3].chatReferences,[])
  }finally{await act(async()=>renderer.unmount())}
})

test('removing a server recipient revokes its structured grant but leaves the literal draft intact',async()=>{
  reset()
  const renderer=await render()
  try{
    await type(renderer,'@@')
    await act(async()=>recipient(renderer).props.onPress())
    const remove=renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Remove reference to Mac Studio')
    assert.ok(remove)
    await act(async()=>remove.props.onPress())
    assert.deepEqual(store.getState().teamReferencesBySession.chat,[])
    assert.equal(store.getState().drafts.chat,'@@Mac Studio ')
    assert.equal(byID(renderer,'composer-team-references').length,0)
    await click(renderer,'chat-send')
    assert.deepEqual(fixture.sends[0][3].teamReferences,[])
  }finally{await act(async()=>renderer.unmount())}
})

test('editing inside a selected @@ name revokes it instead of silently routing changed text',async()=>{
  reset()
  const renderer=await render()
  try{
    await type(renderer,'@@')
    await act(async()=>recipient(renderer).props.onPress())
    await type(renderer,'@@Mac Studio altered ')
    assert.equal(store.getState().teamReferencesBySession.chat.length,1,'Text after the selected token keeps its exact target')
    await type(renderer,'@@Mac StXdio altered ')
    assert.deepEqual(store.getState().teamReferencesBySession.chat,[])
    assert.equal(store.getState().drafts.chat,'@@Mac StXdio altered ','Text typed into the name stays as typed; only the grant is revoked')
  }finally{await act(async()=>renderer.unmount())}
})

test('unsupported @@ explains capability requirements without disguising the token as local @Chat',async()=>{
  reset({health:{ok:true}})
  const renderer=await render()
  try{
    await type(renderer,'@@')
    assert.equal(byID(renderer,'team-target-error').length,1)
    assert.deepEqual(fixture.reads,[])
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[])
    await click(renderer,'team-target-picker-close')
    assert.equal(renderer.root.findAllByType('Modal').length,0)
    assert.equal(store.getState().drafts.chat,'@@')
  }finally{await act(async()=>renderer.unmount())}
})

function withLocalChats(){
  const value=health()
  value.capabilities.cross_chat_handoffs_v1={available:true,version:7,actions:['route','instruction','request_reply','final_result'],supported_target_backends:['codex','claude'],features:{durable_route_grants:true,agent_cross_chat_routes:true,agent_ambient_local_handoffs:false,route_hint_mentions:true},agent_routes:{client_capability:'agent_cross_chat_routes_v2',policy:'default_deny',actions:['instruction','request_reply']}}
  return value
}

test('fast @@ wins over the single-@ picker even when local chat routing is enabled',async()=>{
  reset({health:withLocalChats()})
  const renderer=await render()
  try{
    await type(renderer,'@')
    assert.equal(renderer.root.findAllByType('Modal').length,0)
    await type(renderer,'@@')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    assert.equal(byID(renderer,'team-target-search').length,1)
    assert.equal(byID(renderer,'chat-target-search').length,0)
    assert.equal(renderer.root.findAllByType('Modal').length,1)
  }finally{await act(async()=>renderer.unmount())}
})

for(const entry of ['button','second @'])test(`local chat picker switches to servers via ${entry} only after its iOS sheet dismisses`,async()=>{
  reset({health:withLocalChats()})
  const renderer=await render()
  try{
    await type(renderer,'@')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    assert.equal(byID(renderer,'chat-target-search').length,1)
    const dismiss=renderer.root.findByType('Modal').props.onDismiss
    if(entry==='button')await click(renderer,'chat-target-team-network')
    else await act(async()=>byID(renderer,'chat-target-search')[0].props.onChangeText('@Mac'))
    assert.equal(renderer.root.findAllByType('Modal').length,0,'Two native sheets must not compete')
    await act(async()=>dismiss())
    assert.equal(byID(renderer,'team-target-search').length,1)
    assert.ok(recipient(renderer))
    await act(async()=>recipient(renderer).props.onPress())
    assert.equal(store.getState().drafts.chat,'@@Mac Studio ')
    assert.equal(store.getState().teamReferencesBySession.chat.length,1)
  }finally{await act(async()=>renderer.unmount())}
})

test('Add menu exposes a direct server recipient picker without requiring typed sigils',async()=>{
  reset()
  const renderer=await render()
  try{
    await click(renderer,'chat-attach')
    // One Add dialog on both platforms; iOS draws all of its buttons.
    const add=fixture.alerts.find(([title])=>title==='Add')
    const button=add?.[2]?.find(entry=>entry.text==='Reference a server (@@)')
    assert.ok(button)
    await act(async()=>button.onPress())
    assert.ok(recipient(renderer))
    await act(async()=>recipient(renderer).props.onPress())
    assert.equal(store.getState().drafts.chat,'@@Mac Studio ')
    assert.equal(store.getState().teamReferencesBySession.chat.length,1)
  }finally{await act(async()=>renderer.unmount())}
})

const targetSession=(id='target')=>({id,title:`Chat ${id}`,backend:'codex',folder:'Work',status:'idle'})
const route=(id='route',target='target')=>({route_id:id,revision:`opaque-${id}-revision`,alias:`Chat ${target}`,target_session_id:target,actions:['instruction','request_reply'],created_at:'2026-09-01T00:00:00Z',updated_at:'2026-09-01T00:00:00Z',target:{title:`Chat ${target}`,folder:'Work',backend:'codex',available:true,unavailable_reason:null}})
function resetRoutes(patch={}){reset({health:withLocalChats(),sessions:[{id:'chat',title:'Mobile',backend:'codex'},targetSession(),targetSession('new')],agentRoutesBySession:{chat:{routes:[route()],max_routes:2}},...patch})}
async function renderChatPicker(overrides={}){
  let renderer
  const props={visible:true,width:fixture.width,query:'',sourceSessionId:'chat',supportedTargetBackends:['codex','claude'],references:[],requestReplySupported:true,referenceLimitReached:false,onQueryChange(){},onTeamNetwork(){},onSelect(value){fixture.selected=value;return true},onClose(){},onDidDismiss(){},...overrides}
  await act(async()=>{renderer=TestRenderer.create(React.createElement(ChatTargetPicker,props))})
  return {renderer,props}
}

for(const [width,scheme] of [[320,'dark'],[834,'light']])test(`chat access picker renders granted/pending permissions and usable controls at ${width} ${scheme}`,async()=>{
  resetRoutes();fixture.width=width;fixture.scheme=scheme
  const {renderer}=await renderChatPicker()
  try{
    assert.match(texts(renderer),/Granted · Send \+ Ask/)
    assert.match(texts(renderer),/Will grant when sent · Send \+ Ask/)
    assert.doesNotMatch(texts(renderer),/opaque-route-revision/)
    assert.deepEqual(fixture.routeReads,[['chat',1]])
    const revoke=byID(renderer,'chat-route-revoke-route')[0]
    assert.equal(revoke.props.disabled,false)
    assert.ok(revoke.props.style({pressed:false}).flat().some(value=>value?.minHeight>=44))
    await act(async()=>{const choose=byID(renderer,'chat-target-new')[0].props.onPress;choose();choose()})
    assert.equal(fixture.selected.id,'new')
  }finally{await act(async()=>renderer.unmount())}
})

test('route capacity blocks only new grants; existing and already-pending targets remain available',async()=>{
  resetRoutes({agentRoutesBySession:{chat:{routes:[route()],max_routes:1}}})
  const {renderer,props}=await renderChatPicker()
  try{
    assert.equal(byID(renderer,'chat-target-new')[0].props.disabled,true)
    assert.equal(byID(renderer,'chat-target-target')[0].props.disabled,false)
    assert.equal(byID(renderer,'chat-route-capacity').length,1)
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,references:[{session_id:'new',action:'route',grant_intent:true}]})))
    assert.equal(byID(renderer,'chat-target-new')[0].props.disabled,false)
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,referenceLimitReached:true})))
    assert.equal(byID(renderer,'chat-target-target')[0].props.disabled,true)
    assert.equal(byID(renderer,'chat-route-revoke-route')[0].props.disabled,false,'Access may still be revoked when the draft reference limit is full')
  }finally{await act(async()=>renderer.unmount())}
})

test('detached unavailable grants can be revoked with exact opaque revision and no duplicate taps',async()=>{
  const detached=route('detached','archived');detached.target.available=false
  resetRoutes({agentRoutesBySession:{chat:{routes:[detached],max_routes:4}}})
  const pending=deferred();store.setState({revokeAgentRoute:async(...args)=>{fixture.revokes.push(args);return pending.promise}})
  const {renderer}=await renderChatPicker()
  try{
    assert.equal(byID(renderer,'chat-detached-route-detached').length,1)
    assert.match(texts(renderer),/Target unavailable/)
    await act(async()=>{const revoke=byID(renderer,'chat-route-revoke-detached')[0].props.onPress;revoke();revoke()})
    assert.deepEqual(fixture.revokes,[['chat','detached','opaque-detached-revision',1]])
    await act(async()=>pending.resolve(true))
  }finally{await act(async()=>renderer.unmount())}
})

test('permission loading/errors are visible and Retry, close, and server switch all work',async()=>{
  resetRoutes({agentRouteLoadingSessionIds:new Set(['chat'])})
  let closes=0,switches=0
  const {renderer}=await renderChatPicker({onClose(){closes++},onTeamNetwork(){switches++}})
  try{
    assert.equal(byID(renderer,'chat-routes-loading').length,1)
    await act(async()=>store.setState({agentRouteLoadingSessionIds:new Set(),agentRouteErrorsBySession:{chat:'Access changed; retry.'}}))
    assert.match(texts(renderer),/Access changed; retry/)
    await click(renderer,'chat-routes-retry');assert.equal(fixture.routeReads.length,2)
    await click(renderer,'chat-target-team-network');assert.equal(switches,1)
    await click(renderer,'chat-target-picker-close');assert.equal(closes,1)
    await act(async()=>store.setState({connected:false}))
    assert.equal(byID(renderer,'chat-target-target')[0].props.disabled,true)
    assert.equal(byID(renderer,'chat-route-revoke-route')[0].props.disabled,true)
  }finally{await act(async()=>renderer.unmount())}
})

test('revalidation releases hung revoke without allowing stale callbacks or old completion to unlock the fresh request',async()=>{
  resetRoutes();const old=deferred(),fresh=deferred()
  store.setState({revokeAgentRoute:async(...args)=>{fixture.revokes.push(args);return fixture.revokes.length===1?old.promise:fresh.promise}})
  const {renderer}=await renderChatPicker()
  try{
    const stale=byID(renderer,'chat-route-revoke-route')[0].props.onPress
    await act(async()=>stale())
    await act(async()=>{fixture.client.validationRevision++;store.setState({health:withLocalChats()})})
    await act(async()=>stale());assert.equal(fixture.revokes.length,1)
    await click(renderer,'chat-route-revoke-route');assert.equal(fixture.revokes.length,2)
    await act(async()=>old.resolve(true))
    await click(renderer,'chat-route-revoke-route');assert.equal(fixture.revokes.length,2)
    await act(async()=>fresh.resolve(true))
  }finally{await act(async()=>renderer.unmount())}
})

test('rejected target selections do not lock the picker, and captured handlers cannot act after scope change',async()=>{
  resetRoutes();let selections=0
  const {renderer}=await renderChatPicker({onSelect(){selections++;return false}})
  try{
    const select=byID(renderer,'chat-target-new')[0].props.onPress
    await act(async()=>{select();select()});assert.equal(selections,2)
    await act(async()=>store.setState({profileGeneration:2}))
    await act(async()=>select());assert.equal(selections,2)
    await click(renderer,'chat-target-new');assert.equal(selections,3)
  }finally{await act(async()=>renderer.unmount())}
})

test('a bare /goal opens the Antigravity goal editor without a turn, and `/goal <objective>` goes to the CLI as the message',async()=>{
  reset({sessions:[{id:'chat',title:'Mobile',backend:'gemini'}],health:{...health(),capabilities:{...health().capabilities,gemini_backend:{available:true,version:1,goals:true}}}})
  const renderer=await render()
  try{
    assert.equal(byID(renderer,'composer-goal-button').length,1)
    assert.equal(byID(renderer,'composer-goal-button')[0].props.accessibilityLabel,'Antigravity goal')
    await type(renderer,'/goal')
    await click(renderer,'chat-send')
    assert.equal(fixture.sends.length,0)
    assert.equal(byID(renderer,'antigravity-goal-editor-sheet').length,1)
    await type(renderer,'/goal ship it')
    await click(renderer,'chat-send')
    assert.equal(fixture.sends.length,1)
    assert.equal(fixture.sends[0][3].admittedDraft,'/goal ship it')
  }finally{await act(async()=>renderer.unmount())}
})

test('Cursor goal button and /goal commands drive native Cursor goals',async()=>{
  const setCalls=[], clearCalls=[]
  fixture.cursorRuntime={
    supported:true,
    runtime:{available:true,features:{goals:true},goal:{objective:'Finish tests',status:'active'}},
    setGoal:async input=>{setCalls.push(input);return null},
    clearGoal:async()=>{clearCalls.push(true);return null},
  }
  reset({sessions:[{id:'chat',title:'Mobile',backend:'cursor'}],health:{...health(),capabilities:{...health().capabilities,cursor_controls:{available:true,version:1,features:{goals:true}}}}})
  const renderer=await render()
  try{
    const button=byID(renderer,'composer-goal-button')[0]
    assert.ok(button,'Cursor chat renders a visible Goal button')
    assert.equal(button.props.accessibilityLabel,'Cursor goal')
    assert.equal(button.props.accessibilityState?.selected,true,'active Cursor goal highlights the Goal button')
    await click(renderer,'composer-goal-button')
    assert.equal(byID(renderer,'cursor-goal-editor-sheet').length,1)
    await type(renderer,'/goal ship cursor goals')
    await click(renderer,'chat-send')
    assert.equal(fixture.sends.length,0)
    assert.deepEqual(setCalls,[{objective:'ship cursor goals',action:'start'}])
    await type(renderer,'/goal clear')
    await click(renderer,'chat-send')
    assert.equal(clearCalls.length,1)
  }finally{delete fixture.cursorRuntime;await act(async()=>renderer.unmount())}
})

test('Codex keeps a goal entry while disabled but respects unsupported servers',async()=>{
  for(const supported of [true,false]){
    fixture.codexRuntime={goalsSupported:supported,goalsEnabled:false,runtime:{goals_enabled:false}}
    reset({sessions:[{id:'chat',title:'Mobile',backend:'codex'}]})
    const renderer=await render()
    try{
      assert.equal(byID(renderer,'composer-goal-button').length,supported?1:0)
      if(supported){
        await click(renderer,'composer-goal-button')
        assert.equal(byID(renderer,'codex-goal-editor-sheet').length,1)
        assert.equal(fixture.sends.length,0)
      }
    }finally{delete fixture.codexRuntime;await act(async()=>renderer.unmount())}
  }
})

test('composer Goal button appears for Codex and Claude chats when goals are available and opens their editors',async()=>{
  fixture.codexRuntime={goalsSupported:true,goalsEnabled:true,runtime:{goal:null}}
  reset({sessions:[{id:'chat',title:'Mobile',backend:'codex'}]})
  let renderer=await render()
  try{
    assert.equal(byID(renderer,'composer-goal-button')[0].props.accessibilityLabel,'Codex goal')
    await click(renderer,'composer-goal-button')
    assert.equal(byID(renderer,'codex-goal-editor-sheet').length,1)
  }finally{delete fixture.codexRuntime;await act(async()=>renderer.unmount())}

  fixture.claudeRuntime={supported:true,runtime:{features:{goals:true},goal:null}}
  fixture.prompts=[]
  reset({sessions:[{id:'chat',title:'Mobile',backend:'claude'}]})
  renderer=await render()
  try{
    assert.equal(byID(renderer,'composer-goal-button')[0].props.accessibilityLabel,'Claude goal')
    await click(renderer,'composer-goal-button')
    assert.equal(fixture.prompts[0].title,'Claude goal')
  }finally{delete fixture.claudeRuntime;delete fixture.prompts;await act(async()=>renderer.unmount())}
})

test('composer disables Send while granted access is being revoked',async()=>{
  resetRoutes({drafts:{chat:'Hello'},revokingAgentRouteIds:new Set(['chat:route'])})
  const renderer=await render()
  try{
    assert.equal(byID(renderer,'chat-send')[0].props.disabled,true)
    await act(async()=>store.setState({revokingAgentRouteIds:new Set()}))
    assert.equal(byID(renderer,'chat-send')[0].props.disabled,false)
    await click(renderer,'chat-send');assert.equal(fixture.sends.length,1)
  }finally{await act(async()=>renderer.unmount())}
})

// The hub lists every live server's chats; the active server ('local-server') is one of them.
const remoteChat=(id,title,extra={})=>({id,title,folder:'Work',backend:'codex',cross_chat_handoff_supported:true,updated_at:'2026-10-01T00:00:00Z',...extra})
function crossServerHealth(){const value=withLocalChats();value.capabilities.cross_server_mail_v1={available:true};return value}
function resetCrossServer({localHub=false,patch={}}={}){
  resetRoutes({health:crossServerHealth(),...patch})
  fixture.crossServerReads=0;fixture.pairs=[]
  fixture.crossServer={servers:[
    {server_identity:'local-server',name:localHub?'':'mac_mini',chats:[remoteChat('target','Chat target')]},
    {server_identity:'hub-server',name:'',chats:[remoteChat('hub-chat','Hub planning',{backend:'claude'}),remoteChat('hub-old','Hub legacy',{cross_chat_handoff_supported:false})]},
    {server_identity:'l40-server',name:'osmo_dev_l40',chats:[remoteChat('l40-chat','Launch agent team 负载均衡检查')]},
  ]}
  fixture.client.crossServerChats=async()=>{fixture.crossServerReads++;return fixture.crossServer}
  fixture.client.createCrossServerPair=async input=>{fixture.pairs.push(input)}
}
const rowIDs=renderer=>renderer.root.findAll(node=>typeof node.type==='string'&&/^chat-target-(?!server-|search$|list$|picker-close$|team-network$|reference-limit$)/.test(node.props.testID??'')).map(node=>node.props.testID)
const tagOf=(renderer,id)=>byID(renderer,`chat-target-server-${id}`).map(node=>node.children.join(''))

test('chat picker lists other servers under the hub with server tags, hub chats untagged, from one request per open',async()=>{
  resetCrossServer()
  const {renderer,props}=await renderChatPicker()
  try{
    assert.equal(fixture.crossServerReads,1)
    assert.deepEqual(new Set(rowIDs(renderer)),new Set(['chat-target-target','chat-target-new','chat-target-remote:hub-server:hub-chat','chat-target-remote:l40-server:l40-chat']),'A chat without cross-chat support is not listed; this server comes from its own session list')
    assert.deepEqual(tagOf(renderer,'remote:l40-server:l40-chat'),['osmo_dev_l40'])
    assert.deepEqual(tagOf(renderer,'remote:hub-server:hub-chat'),[],'Hub chats carry no server tag')
    assert.deepEqual(tagOf(renderer,'target'),['mac_mini'],'This server is not the hub, so its own chats are tagged')
    assert.match(texts(renderer),/Pairs with this chat when sent/)
    for(const query of ['launch 负载','lnch','l40']){
      await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query})))
      assert.deepEqual(rowIDs(renderer),['chat-target-remote:l40-server:l40-chat'],`Fuzzy query ${query}`)
    }
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query:'mac_mini'})))
    assert.deepEqual(new Set(rowIDs(renderer)),new Set(['chat-target-target','chat-target-new']),'This server\'s tag matches its own chats')
    // A pasted chat id finds its chat by substring only.
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query:'hub-chat'})))
    assert.deepEqual(rowIDs(renderer),['chat-target-remote:hub-server:hub-chat'])
    assert.equal(fixture.crossServerReads,1,'Typing never refetches')
    let chosen=null
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query:'',onSelectCrossServer(server,chat){chosen=[server.server_identity,chat.id];return true}})))
    await click(renderer,'chat-target-remote:l40-server:l40-chat')
    assert.deepEqual(chosen,['l40-server','l40-chat'])
    const reread=deferred();fixture.client.crossServerChats=()=>{fixture.crossServerReads++;return reread.promise}
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,visible:false})))
    await act(async()=>renderer.update(React.createElement(ChatTargetPicker,props)))
    assert.equal(fixture.crossServerReads,2,'Each open reads the hub once')
    assert.equal(rowIDs(renderer).length,4,'The list from the last open shows while the hub answers again')
  }finally{await act(async()=>renderer.unmount())}
})

test('chat picker finds a chat by the session id its header shows, on this server and on another one',async()=>{
  const opened='7f3e9c1a-4b2d-4e8a-9c1f-2a3b4c5d6e7f',notOpened='019a3f2c-7b1e-7c43-9a51-0d6e8f2b4c11',remote='0b1c2d3e-4f50-4617-8293-a4b5c6d7e8f9'
  const beforeRewind='a1b2c3d4-0000-4000-8000-000000000001',afterRewind='a1b2c3d4-0000-4000-8000-000000000002'
  resetCrossServer({patch:{sessions:[{id:'chat',title:'Mobile',backend:'codex'},{...targetSession(),gemini_session_id:opened},targetSession('new'),{...targetSession('quote'),title:`Investigate ${opened}`},{...targetSession('rewound'),session_id:beforeRewind}]}})
  // The hub's records of this server's chats carry the session ids the chat list omits.
  fixture.crossServer.servers[0].chats=[remoteChat('new','Chat new',{provider_session_id:notOpened}),remoteChat('rewound','Chat rewound',{provider_session_id:afterRewind})]
  fixture.crossServer.servers[2].chats=[remoteChat('l40-chat','Launch agent team 负载均衡检查',{provider_session_id:remote})]
  const pending=deferred();fixture.client.crossServerChats=()=>pending.promise
  const {renderer,props}=await renderChatPicker()
  try{
    const listed=async query=>{await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query})));return rowIDs(renderer)}
    assert.deepEqual(await listed('7f3e9c1a'),['chat-target-quote','chat-target-target'],'Without the hub list, a part of an opened chat\'s id: the title that quotes it stays above')
    assert.deepEqual(await listed(opened.toUpperCase()),['chat-target-target','chat-target-quote'],'The complete id puts its chat first')
    assert.deepEqual(await listed('019a3f2c'),[],'Without the hub list a chat this app has not opened is not found by session id')
    await act(async()=>pending.resolve(fixture.crossServer))
    assert.deepEqual(await listed('019a3f2c'),['chat-target-new'],'A chat this app has not opened')
    assert.deepEqual(await listed('0B1C2D3E'),['chat-target-remote:l40-server:l40-chat'])
    assert.deepEqual(await listed(remote),['chat-target-remote:l40-server:l40-chat'])
    assert.deepEqual(await listed('hub-chat'),['chat-target-remote:hub-server:hub-chat'],'A server older than the field: still found by chat id')
    assert.deepEqual(await listed(beforeRewind),['chat-target-rewound'],'The id this app holds from before a rewind on another device')
    assert.deepEqual(await listed(afterRewind),['chat-target-rewound'],'The hub\'s current id of the same chat')
  }finally{await act(async()=>renderer.unmount())}
})

test('chat picker shows only this server while the hub list loads, fails, or lacks this server; stale lists are dropped',async()=>{
  resetCrossServer({localHub:true})
  const pending=deferred();fixture.client.crossServerChats=()=>pending.promise
  const {renderer}=await renderChatPicker()
  try{
    assert.deepEqual(new Set(rowIDs(renderer)),new Set(['chat-target-target','chat-target-new']))
    await act(async()=>pending.resolve(fixture.crossServer))
    assert.equal(rowIDs(renderer).length,4)
    assert.deepEqual(tagOf(renderer,'target'),[],'The hub\'s own chats carry no tag')
  }finally{await act(async()=>renderer.unmount())}
  for(const answer of [()=>Promise.reject(new Error('hub offline')),async()=>({servers:fixture.crossServer.servers.slice(1)})]){
    resetCrossServer();fixture.client.crossServerChats=answer
    const {renderer}=await renderChatPicker()
    try{assert.deepEqual(new Set(rowIDs(renderer)),new Set(['chat-target-target','chat-target-new']))}
    finally{await act(async()=>renderer.unmount())}
  }
  resetCrossServer()
  const reads=[];fixture.client.crossServerChats=()=>{const read=deferred();reads.push(read);return read.promise}
  const second=await renderChatPicker()
  const remoteRows=()=>rowIDs(second.renderer).filter(id=>id.startsWith('chat-target-remote:')).length
  try{
    await act(async()=>store.setState({profileGeneration:2}))
    assert.equal(reads.length,2,'A profile generation change rereads the hub')
    await act(async()=>reads[0].resolve(fixture.crossServer))
    assert.equal(remoteRows(),0,'A response for the previous profile generation must not populate the picker')
    await act(async()=>reads[1].resolve(fixture.crossServer))
    assert.equal(remoteRows(),2)
    await act(async()=>store.setState({profileGeneration:3}))
    assert.equal(remoteRows(),0,'The list kept from the previous profile generation is not shown')
  }finally{await act(async()=>second.renderer.unmount())}
  resetCrossServer({patch:{health:withLocalChats()}})
  const unsupported=await renderChatPicker()
  try{assert.equal(fixture.crossServerReads,0,'Without the capability the hub is never asked')}
  finally{await act(async()=>unsupported.renderer.unmount())}
})

test('a chat on another server becomes a tagged chip that is paired through the hub before the turn is sent',async()=>{
  resetCrossServer()
  const renderer=await render()
  try{
    await type(renderer,'Ask @')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    await click(renderer,'chat-target-remote:l40-server:l40-chat')
    const draft='Ask @Launch agent team 负载均衡检查 · osmo_dev_l40 '
    assert.equal(store.getState().drafts.chat,draft)
    const reference={session_id:'l40-chat',display_title_snapshot:'Launch agent team 负载均衡检查 · osmo_dev_l40',source_text_start:4,source_text_end:draft.length-1,action:'route',target_kind:'cross_server',target_server_identity:'l40-server'}
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[reference])
    assert.match(texts(renderer),/Pairs when sent/)
    const pairing=deferred();fixture.client.createCrossServerPair=input=>{fixture.pairs.push(input);return pairing.promise}
    await click(renderer,'chat-send')
    assert.deepEqual(fixture.pairs,[{source_server_identity:'local-server',source_session_id:'chat',target_server_identity:'l40-server',target_session_id:'l40-chat',target_label:'Launch agent team 负载均衡检查'}])
    assert.equal(fixture.sends.length,0,'The turn waits until the hub has paired the chats')
    await act(async()=>pairing.resolve())
    assert.equal(fixture.sends.length,1)
    assert.deepEqual(fixture.sends[0][3].chatReferences,[reference],'The chip still reaches the store, which needs it to consume or restore the draft')
  }finally{await act(async()=>renderer.unmount())}
})

test('pasted id tokens become the chips the picker inserts: this server\'s at once, another server\'s once the hub lists it',async()=>{
  const local='sess_0123456789abcdef',remote='sess_fedcba9876543210',unknown='sess_00000000000000aa'
  resetCrossServer({patch:{sessions:[{id:'chat',title:'Mobile',backend:'codex'},{...targetSession(local),title:'Alpha renamed'}],agentRoutesBySession:{chat:{routes:[],max_routes:16}}}})
  fixture.crossServer={servers:[{server_identity:'local-server',name:'mac_mini',chats:[]},{server_identity:'l40-server',name:'osmo_dev_l40',chats:[remoteChat(remote,'Launch')]}]}
  const hub=deferred();fixture.client.crossServerChats=()=>{fixture.crossServerReads++;return hub.promise}
  const renderer=await render()
  try{
    await type(renderer,'Ask ')
    assert.equal(fixture.crossServerReads,0)
    // A paste arrives as a text change, which Android repeats with the same text once the ids are chips.
    await type(renderer,`Ask @${remote} and @${local}\nor @${unknown} now`)
    await type(renderer,`Ask @${remote} and @${local}\nor @${unknown} now`)
    const pasted=`Ask @${remote} and @Alpha renamed\nor @${unknown} now`
    const localChip={session_id:local,display_title_snapshot:'Alpha renamed',source_text_start:pasted.indexOf('@Alpha'),source_text_end:pasted.indexOf('\nor'),action:'route',grant_intent:true}
    assert.equal(store.getState().drafts.chat,pasted)
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[localChip])
    assert.equal(fixture.crossServerReads,1,'The paste reads the hub list once')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    assert.equal(renderer.root.findAllByType('Modal').length,0,'The pasted @s open no chat picker')
    await act(async()=>hub.resolve(fixture.crossServer))
    const chipped=`Ask @Launch · osmo_dev_l40 and @Alpha renamed\nor @${unknown} now`
    const shift=chipped.length-pasted.length
    assert.equal(store.getState().drafts.chat,chipped)
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[
      {session_id:remote,display_title_snapshot:'Launch · osmo_dev_l40',source_text_start:4,source_text_end:26,action:'route',target_kind:'cross_server',target_server_identity:'l40-server'},
      {...localChip,source_text_start:localChip.source_text_start+shift,source_text_end:localChip.source_text_end+shift},
    ])
    // Sent like a picked chip: the hub pairs the chats under the chip's title first.
    await click(renderer,'chat-send')
    assert.deepEqual(fixture.pairs,[{source_server_identity:'local-server',source_session_id:'chat',target_server_identity:'l40-server',target_session_id:remote,target_label:'Launch'}])
  }finally{await act(async()=>renderer.unmount())}
})

test('a pasted id token stays as text when the chat is already a chip, or the paste was edited before the hub answered',async()=>{
  const local='sess_0123456789abcdef',remote='sess_fedcba9876543210'
  resetCrossServer({patch:{sessions:[{id:'chat',title:'Mobile',backend:'codex'},{...targetSession(local),title:'Alpha'}],agentRoutesBySession:{chat:{routes:[],max_routes:16}}}})
  fixture.crossServer={servers:[{server_identity:'local-server',name:'mac_mini',chats:[]},{server_identity:'l40-server',name:'osmo_dev_l40',chats:[remoteChat(remote,'Launch')]}]}
  const hub=deferred();fixture.client.crossServerChats=()=>hub.promise
  const renderer=await render()
  try{
    await type(renderer,`@${local} @${local} @${remote}`)
    await type(renderer,`@Alpha @${local} @${remote}!`)
    await act(async()=>hub.resolve(fixture.crossServer))
    assert.equal(store.getState().drafts.chat,`@Alpha @${local} @${remote}!`)
    assert.deepEqual(store.getState().chatReferencesBySession.chat.map(reference=>reference.session_id),[local])
  }finally{await act(async()=>renderer.unmount())}
})

test('a paste waiting for the hub list stays as text when an @ picker opens for a mention after it',async()=>{
  const remote='sess_fedcba9876543210'
  resetCrossServer()
  fixture.crossServer={servers:[{server_identity:'local-server',name:'mac_mini',chats:[]},{server_identity:'l40-server',name:'osmo_dev_l40',chats:[remoteChat(remote,'Launch')]}]}
  const hub=deferred();fixture.client.crossServerChats=()=>{fixture.crossServerReads++;return hub.promise}
  const renderer=await render()
  try{
    await type(renderer,`Ask @${remote} and @Chat t`)
    await act(async()=>hub.resolve(fixture.crossServer))
    assert.equal(store.getState().drafts.chat,`Ask @${remote} and @Chat t`,'The picker about to open holds a span of this text')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    await click(renderer,'chat-target-target')
    assert.equal(store.getState().drafts.chat,`Ask @${remote} and @Chat target `)
    assert.deepEqual(store.getState().chatReferencesBySession.chat.map(reference=>[reference.session_id,reference.source_text_start]),[['target',31]])
  }finally{await act(async()=>renderer.unmount())}
})

test('an @ typed just before a pasted chat id becomes part of its chip',async()=>{
  const local='sess_0123456789abcdef'
  resetRoutes({sessions:[{id:'chat',title:'Mobile',backend:'codex'},{...targetSession(local),title:'Alpha'}],agentRoutesBySession:{chat:{routes:[],max_routes:16}}})
  const renderer=await render()
  try{
    await type(renderer,'Ask @')
    await type(renderer,`Ask @${local}`)
    assert.equal(store.getState().drafts.chat,'Ask @Alpha ')
    assert.deepEqual(store.getState().chatReferencesBySession.chat.map(reference=>reference.session_id),[local])
  }finally{await act(async()=>renderer.unmount())}
})

// iOS (this fixture's platform) moves the caret out of a chip one frame later: wait for that frame.
const nextFrame=()=>new Promise(resolve=>requestAnimationFrame(()=>resolve()))
const select=async(renderer,caret)=>act(async()=>{byID(renderer,'chat-composer-input')[0].props.onSelectionChange({nativeEvent:{selection:{start:caret,end:caret}}});await nextFrame()})
const inputText=node=>node.children.map(child=>typeof child==='string'?child:inputText(child)).join('')
test('a picked chat is one block inside the input and Backspace at its end removes it with its pill',async()=>{
  resetRoutes()
  const renderer=await render()
  try{
    await type(renderer,'Ask @')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    await click(renderer,'chat-target-target')
    await type(renderer,'Ask @Chat target now')
    const input=byID(renderer,'chat-composer-input')[0]
    assert.equal(inputText(input),'Ask @Chat target now')
    const block=input.findAll(node=>node.type==='Text'&&node.props.style?.backgroundColor)
    assert.deepEqual(block.map(node=>[node.children.join(''),node.props.style]),[['@Chat target',{color:dark.blue,backgroundColor:`${dark.blue}33`}]])
    assert.equal(byID(renderer,'composer-chat-references').length,1)
    // Android Backspace arrives as the text without the chip's last character.
    await select(renderer,16)
    await type(renderer,'Ask @Chat targe now')
    assert.equal(store.getState().drafts.chat,'Ask now')
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[])
    assert.equal(byID(renderer,'composer-chat-references').length,0)
    assert.equal(inputText(byID(renderer,'chat-composer-input')[0]),'Ask now')
    // The field first echoes the IME's caret in the cut text, then applies the
    // new text keeping the caret's distance from the end (7 - 4 = 3).
    await select(renderer,15)
    assert.deepEqual(fixture.selections,[])
    await select(renderer,3)
    assert.deepEqual(fixture.selections,[[4,4]],'The caret lands where the chip began')
  }finally{await act(async()=>renderer.unmount())}
})

test('a change whose text repeats an earlier one is still applied unless that one made chips of a paste',async()=>{
  const reference={session_id:'target',display_title_snapshot:'Chat target',source_text_start:4,source_text_end:16,action:'route',grant_intent:true}
  resetRoutes({drafts:{chat:'Ask @Chat target now'},chatReferencesBySession:{chat:[reference]}})
  const renderer=await render()
  try{
    await select(renderer,16)
    await type(renderer,'Ask @Chat targe now')
    assert.equal(store.getState().drafts.chat,'Ask now','Backspace at the chip removes it')
    // A paste that happens to give the field the same text as the Backspace did.
    await type(renderer,'Ask @Chat targe now')
    assert.equal(store.getState().drafts.chat,'Ask @Chat targe now')
  }finally{await act(async()=>renderer.unmount())}
})

test('on iOS the caret leaves a chip one frame after the tap, once TextInput holds the latest event count',async()=>{
  // A tap that ends an autocorrect session sends a same-text change with the selection; a selection
  // command issued in that batch carries the old event count and iOS ignores it (seen on the iPad simulator).
  const reference={session_id:'target',display_title_snapshot:'Chat target',source_text_start:4,source_text_end:16,action:'route',grant_intent:true}
  resetRoutes({drafts:{chat:'Ask @Chat target now'},chatReferencesBySession:{chat:[reference]}})
  const renderer=await render()
  const realFrame=globalThis.requestAnimationFrame
  const frames=[]
  try{
    globalThis.requestAnimationFrame=callback=>frames.push(callback)
    await act(async()=>{
      byID(renderer,'chat-composer-input')[0].props.onChangeText('Ask @Chat target now')
      byID(renderer,'chat-composer-input')[0].props.onSelectionChange({nativeEvent:{selection:{start:8,end:8}}})
    })
    assert.deepEqual(fixture.selections,[],'No selection command in the batch of the text event')
    await act(async()=>{for(const callback of frames.splice(0))callback(Date.now())})
    assert.deepEqual(fixture.selections,[[4,4]])
    globalThis.requestAnimationFrame=realFrame
    await type(renderer,'Ask x@Chat target now')
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[{...reference,source_text_start:5,source_text_end:17}])
  }finally{globalThis.requestAnimationFrame=realFrame;await act(async()=>renderer.unmount())}
})

test('on Android the caret leaves a chip in the selection event itself, without waiting a frame',async()=>{
  const reference={session_id:'target',display_title_snapshot:'Chat target',source_text_start:4,source_text_end:16,action:'route',grant_intent:true}
  resetRoutes({drafts:{chat:'Ask @Chat target now'},chatReferencesBySession:{chat:[reference]}})
  fixture.os='android'
  const renderer=await render()
  const realFrame=globalThis.requestAnimationFrame
  const frames=[]
  const selectNow=async caret=>act(async()=>byID(renderer,'chat-composer-input')[0].props.onSelectionChange({nativeEvent:{selection:{start:caret,end:caret}}}))
  try{
    globalThis.requestAnimationFrame=callback=>frames.push(callback)
    await selectNow(8)
    assert.deepEqual(fixture.selections,[[4,4]],'A tap inside goes to the nearer edge, before any frame')
    await selectNow(5)
    assert.deepEqual(fixture.selections,[[4,4],[16,16]],'One step in from the start crosses the chip')
    globalThis.requestAnimationFrame=realFrame
    await act(async()=>{for(const callback of frames.splice(0))callback(Date.now())})
    assert.deepEqual(fixture.selections,[[4,4],[16,16]],'No second, delayed selection command')
  }finally{fixture.os='ios';globalThis.requestAnimationFrame=realFrame;await act(async()=>renderer.unmount())}
})

test('the caret never rests inside a chip, so typing beside it keeps the chip',async()=>{
  const reference={session_id:'target',display_title_snapshot:'Chat target',source_text_start:4,source_text_end:16,action:'route',grant_intent:true}
  resetRoutes({drafts:{chat:'Ask @Chat target now'},chatReferencesBySession:{chat:[reference]}})
  const renderer=await render()
  try{
    await select(renderer,8)
    assert.deepEqual(fixture.selections,[[4,4]],'A tap inside goes to the nearer edge')
    await select(renderer,5)
    assert.deepEqual(fixture.selections,[[4,4],[16,16]],'One step in from the start crosses the chip')
    await select(renderer,4)
    await type(renderer,'Ask @@Chat target now')
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[{...reference,source_text_start:5,source_text_end:17}])
  }finally{await act(async()=>renderer.unmount())}
})

test('a failed pairing shows its error and keeps the draft unsent',async()=>{
  resetCrossServer()
  const draft='@Hub planning hi'
  const reference={session_id:'hub-chat',display_title_snapshot:'Hub planning',source_text_start:0,source_text_end:13,action:'route',target_kind:'cross_server',target_server_identity:'hub-server'}
  store.setState({drafts:{chat:draft},chatReferencesBySession:{chat:[reference]}})
  fixture.client.createCrossServerPair=async()=>{throw new Error('that server is unreachable or does not support cross-server mail')}
  const renderer=await render()
  try{
    await click(renderer,'chat-send')
    assert.equal(fixture.sends.length,0)
    assert.deepEqual(fixture.alerts.map(alert=>alert.slice(0,2)),[['Could not pair chats','that server is unreachable or does not support cross-server mail']])
    assert.equal(store.getState().drafts.chat,draft)
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[reference])
    assert.equal(byID(renderer,'chat-send')[0].props.disabled,false,'Send is available again for a retry')
  }finally{await act(async()=>renderer.unmount())}
})

test('Create new agent tapped before the hub list arrives shows the Server choice when it arrives, from the picker\'s request',async()=>{
  resetCrossServer()
  const hub=deferred();fixture.client.crossServerChats=()=>{fixture.crossServerReads++;return hub.promise}
  fixture.client.createCrossServerChat=async()=>({id:'l40-new',title:'triage',backend:'codex'})
  let pairing=0;fixture.client.createCrossServerPair=async input=>{fixture.pairs.push(input);if(++pairing===1)throw new Error('hub busy')}
  const renderer=await render()
  const serverOptions=()=>renderer.root.findAll(node=>typeof node.type==='string'&&/^new-agent-server-/.test(node.props.testID??'')).map(node=>node.props.accessibilityLabel)
  try{
    await type(renderer,'Ask @')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    // The harness runs the iOS path: the sheet presents from the picker's onDismiss.
    const dismiss=renderer.root.findByType('Modal').props.onDismiss
    await click(renderer,'chat-target-new-agent')
    await act(async()=>dismiss())
    assert.equal(byID(renderer,'new-agent-sheet').length,1)
    assert.deepEqual(serverOptions(),[],'No Server choice before the hub lists the servers')
    await act(async()=>hub.resolve({...fixture.crossServer,create_chats:true}))
    assert.deepEqual(serverOptions(),['This server · mac_mini','Hub','osmo_dev_l40'])
    assert.equal(fixture.crossServerReads,1,'The sheet shows the list the picker asked the hub for')
    await click(renderer,'new-agent-server-l40-server')
    await click(renderer,'new-agent-confirm')
    assert.equal(store.getState().drafts.chat,'Ask @New agent · osmo_dev_l40 ')
    // A retry pairs the chat created by the failed send; the server name recorded at confirm keeps its label "New agent".
    await click(renderer,'chat-send')
    await click(renderer,'chat-send')
    assert.deepEqual(fixture.pairs.map(pair=>[pair.target_server_identity,pair.target_label]),[['l40-server','New agent'],['l40-server','New agent']])
  }finally{await act(async()=>renderer.unmount())}
})

test('a Create new agent pick whose picker dismisses after the profile started switching leaves no hub request open',async()=>{
  resetCrossServer()
  const renderer=await render()
  try{
    await type(renderer,'Ask @')
    await act(async()=>new Promise(resolve=>setTimeout(resolve,280)))
    const dismiss=renderer.root.findByType('Modal').props.onDismiss
    await click(renderer,'chat-target-new-agent')
    await act(async()=>store.setState({switchingProfileId:'other'}))
    await act(async()=>dismiss())
    await act(async()=>store.setState({switchingProfileId:null}))
    assert.equal(byID(renderer,'new-agent-sheet').length,0)
    assert.equal(fixture.crossServerReads,1,'With no picker or sheet open, the hub is not read again')
  }finally{await act(async()=>renderer.unmount())}
})

function asyncTurn(){return {queued_id:'incoming',session_id:'chat',purpose:'cross_chat_handoff_delivery',conversation_mode:'async_route_v1',source_session_id:'target',source_title:'Mac agent',target_session_id:'chat',cross_chat_envelope_id:'envelope',prompt:'Please review the patch.',display_prompt:'Please review the patch.',file_ids:[],position:0}}
function queueHealth(){const value=withLocalChats();value.capabilities.cross_chat_handoffs_v1.version=9;value.capabilities.cross_chat_handoffs_v1.features.exact_queued_delivery_skip=true;return value}
async function renderQueue(overrides={}){
  let renderer
  const props={sessionId:'chat',profileId:'profile',profileGeneration:1,networkDisabled:false,onSent(){},...overrides}
  await act(async()=>{renderer=TestRenderer.create(React.createElement(QueueShelf,props),{createNodeMock:()=>({focus(){},setSelection(start,end){fixture.selections.push([start,end])}})})})
  return {renderer,props}
}
for(const [scheme,background,border] of [['dark',dark.surface,dark.blue],['light',light.surface,light.blue]])test(`incoming async queue uses Zed ${scheme} surface and accent and only exact removal, never Edit or Run now`,async()=>{
  resetRoutes({health:queueHealth(),snapshots:{chat:{queuedTurns:[asyncTurn()]}}});fixture.scheme=scheme
  const {renderer}=await renderQueue()
  try{
    assert.match(texts(renderer),/Chat target/,'The queued sender shows its current title, not the saved Mac agent')
    assert.match(texts(renderer),/Please review the patch/)
    assert.doesNotMatch(texts(renderer),/starts automatically|Run now/)
    const row=byID(renderer,'queued-row-incoming')[0]
    assert.ok(row.props.style.flat().some(value=>value?.backgroundColor===background&&value?.borderColor===border))
    assert.equal(byID(renderer,'queued-send-now-incoming').length,0)
    assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,false)
    await act(async()=>{const skip=byID(renderer,'queued-skip-incoming')[0].props.onPress;skip();skip()})
    assert.deepEqual(fixture.skips,[['chat','incoming',1]])
  }finally{await act(async()=>renderer.unmount())}
})

test('incoming-only queue is visible in Composer, but unsupported exact skip stays disabled',async()=>{
  resetRoutes({snapshots:{chat:{queuedTurns:[asyncTurn()]}}})
  const renderer=await render()
  try{
    assert.equal(byID(renderer,'queued-row-incoming').length,1)
    assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,true)
    assert.match(byID(renderer,'queued-skip-incoming')[0].props.accessibilityHint,/Update AgentsServer/)
  }finally{await act(async()=>renderer.unmount())}
})

test('queue revalidation clears hung action and rejects old closure/completion without unlocking a new skip',async()=>{
  resetRoutes({health:queueHealth(),snapshots:{chat:{queuedTurns:[asyncTurn()]}}})
  const old=deferred(),fresh=deferred()
  store.setState({skipQueuedDelivery:async(...args)=>{fixture.skips.push(args);return fixture.skips.length===1?old.promise:fresh.promise}})
  const {renderer}=await renderQueue()
  try{
    const stale=byID(renderer,'queued-skip-incoming')[0].props.onPress
    await act(async()=>stale());assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,true)
    await act(async()=>{fixture.client.validationRevision++;store.setState({health:queueHealth()})})
    assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,false)
    await act(async()=>stale());assert.equal(fixture.skips.length,1)
    await click(renderer,'queued-skip-incoming');assert.equal(fixture.skips.length,2)
    await act(async()=>old.resolve(true));assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,true)
    await act(async()=>fresh.resolve(true));assert.equal(byID(renderer,'queued-skip-incoming')[0].props.disabled,false)
  }finally{await act(async()=>renderer.unmount())}
})

test('a queued image thumbnail opens the image preview',async()=>{
  resetRoutes({snapshots:{chat:{queuedTurns:[{queued_id:'user',session_id:'chat',prompt:'Look at this',file_ids:['image']}],files:[]}}})
  fixture.client.fileURL=(sessionId,fileId)=>`https://server/${sessionId}/${fileId}`;fixture.client.authHeaders=()=>({Authorization:'Bearer t'})
  const previews=[]
  const {renderer}=await renderQueue({onPreview:(...args)=>previews.push(args)})
  try{
    const thumb=renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Preview Attachment')
    await act(async()=>thumb.props.onPress())
    assert.deepEqual(previews,[['Attachment',{uri:'https://server/chat/image',headers:{Authorization:'Bearer t'},cacheKey:'local-server/chat/image'}]])
  }finally{await act(async()=>renderer.unmount())}
})

test('same-tick queued Save submits once and reconnect preserves unsaved editor text',async()=>{
  const turn={queued_id:'user',session_id:'chat',prompt:'Old text',file_ids:[]}
  resetRoutes({snapshots:{chat:{queuedTurns:[turn]}}})
  const pending=deferred(),updates=[]
  store.setState({updateQueued:async(...args)=>{updates.push(args);return pending.promise}})
  const {renderer}=await renderQueue()
  try{
    const edit=renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Edit queued message')
    await act(async()=>edit.props.onPress())
    await act(async()=>renderer.root.findByType('TextInput').props.onChangeText('Keep this unsaved text'))
    await act(async()=>{fixture.client.validationRevision++;store.setState({health:queueHealth()})})
    assert.equal(inputText(renderer.root.findByType('TextInput')),'Keep this unsaved text')
    await act(async()=>{const save=byID(renderer,'queued-save-user')[0].props.onPress;save();save()})
    assert.equal(updates.length,1)
    await act(async()=>pending.resolve(true))
  }finally{await act(async()=>renderer.unmount())}
})

function chipQueue(turn={prompt:'Ask @Chat target now',chat_references:[{session_id:'target',display_title_snapshot:'Chat target',source_text_start:4,source_text_end:16,action:'route',grant_intent:true}]},patch={}){
  const updates=[]
  resetRoutes({snapshots:{chat:{queuedTurns:[{queued_id:'user',session_id:'chat',file_ids:[],...turn}]}},...patch})
  store.setState({updateQueued:async(...args)=>{updates.push(args);return true}})
  return {prompt:turn.prompt,updates}
}
const editQueued=async renderer=>act(async()=>renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Edit queued message').props.onPress())
const queuedSelect=async(renderer,caret)=>act(async()=>{renderer.root.findByType('TextInput').props.onSelectionChange({nativeEvent:{selection:{start:caret,end:caret}}});await nextFrame()})

test('the queued-message editor draws a chip as one block, keeps the caret out of it and deletes it whole',async()=>{
  const {prompt,updates}=chipQueue()
  const {renderer}=await renderQueue()
  const input=()=>renderer.root.findByType('TextInput')
  try{
    await editQueued(renderer)
    assert.equal(inputText(input()),prompt)
    assert.deepEqual(input().findAll(node=>node.type==='Text'&&node.props.style?.backgroundColor).map(node=>node.children.join('')),['@Chat target'])
    assert.equal(byID(renderer,'queued-chat-references-user').length,1)
    await queuedSelect(renderer,8)
    assert.deepEqual(fixture.selections,[[4,4]],'A tap inside the chip goes to its nearer edge')
    fixture.selections.length=0
    // Android Backspace at the chip's end: the text change, the IME's echo, then the applied caret.
    await queuedSelect(renderer,16)
    await act(async()=>input().props.onChangeText('Ask @Chat targe now'))
    assert.equal(inputText(input()),'Ask now')
    assert.equal(byID(renderer,'queued-chat-references-user').length,0)
    await queuedSelect(renderer,15)
    assert.deepEqual(fixture.selections,[],'The echo of the cut text moves nothing')
    await queuedSelect(renderer,3)
    assert.deepEqual(fixture.selections,[[4,4]],'The caret lands where the chip began')
    await act(async()=>byID(renderer,'queued-save-user')[0].props.onPress())
    assert.deepEqual(updates.map(args=>[args[2],args[3]]),[['Ask now',[]]])
  }finally{await act(async()=>renderer.unmount())}
})

test('Backspace at a queued @@ name removes it and saves no Team reference',async()=>{
  const team={kind:'recipient',recipient_kind:'server',team_id:'team',target_id:'remote-node',display_name_snapshot:'Mac Studio',source_text_start:0,source_text_end:12,grant_intent:true}
  const {updates}=chipQueue({prompt:'@@Mac Studio please check',team_references:[team]})
  const {renderer}=await renderQueue()
  try{
    await editQueued(renderer)
    await queuedSelect(renderer,12)
    await act(async()=>renderer.root.findByType('TextInput').props.onChangeText('@@Mac Studi please check'))
    assert.equal(inputText(renderer.root.findByType('TextInput')),'please check')
    await act(async()=>byID(renderer,'queued-save-user')[0].props.onPress())
    assert.deepEqual(updates.map(args=>[args[2],args[5]]),[['please check',[]]])
  }finally{await act(async()=>renderer.unmount())}
})

test('a queued chip for a chat on another server draws as supported and saves after an edit',async()=>{
  const prompt='Ask @Launch agent · osmo_dev_l40 now'
  const remote={session_id:'l40-chat',display_title_snapshot:'Launch agent · osmo_dev_l40',source_text_start:4,source_text_end:4+'@Launch agent · osmo_dev_l40'.length,action:'route',target_kind:'cross_server',target_server_identity:'l40-server'}
  const {updates}=chipQueue({prompt,chat_references:[remote]},{health:crossServerHealth()})
  const {renderer}=await renderQueue()
  const input=()=>renderer.root.findByType('TextInput')
  try{
    await editQueued(renderer)
    assert.deepEqual(input().findAll(node=>node.type==='Text'&&node.props.style?.backgroundColor).map(node=>[node.children.join(''),node.props.style.color]),[['@Launch agent · osmo_dev_l40',dark.blue]])
    await queuedSelect(renderer,prompt.length)
    await act(async()=>input().props.onChangeText(`${prompt} please`))
    assert.equal(byID(renderer,'queued-save-user')[0].props.disabled,false)
    await act(async()=>byID(renderer,'queued-save-user')[0].props.onPress())
    assert.deepEqual(updates.map(args=>[args[2],args[3]]),[[`${prompt} please`,[remote]]])
  }finally{await act(async()=>renderer.unmount())}
})

test('text typed into a queued chip stays as typed and drops only that reference',async()=>{
  chipQueue()
  const {renderer}=await renderQueue()
  try{
    await editQueued(renderer)
    await act(async()=>renderer.root.findByType('TextInput').props.onChangeText('Ask @Chat tXarget now'))
    assert.equal(inputText(renderer.root.findByType('TextInput')),'Ask @Chat tXarget now')
    assert.equal(byID(renderer,'queued-chat-references-user').length,0)
  }finally{await act(async()=>renderer.unmount())}
})

test('offline remote server inbox remains selectable and its offline state is explained',async()=>{
  reset();const original=fixture.client.teamNetworkGet
  fixture.client.teamNetworkGet=async(...args)=>{const value=await original(...args);if(value.servers)value.servers[0].status='offline';return value}
  const {renderer}=await renderPicker()
  try{assert.match(texts(renderer),/Offline · inbox available/);assert.ok(recipient(renderer));await act(async()=>recipient(renderer).props.onPress());assert.equal(fixture.selected.target.recipient_kind,'server')}
  finally{await act(async()=>renderer.unmount())}
})

function aliasesHealth(){const value=health();value.capabilities.team_bulletin_alias_v1={available:true,version:1,mention:'@@bulletin',legacy_mention:'@@all'};value.capabilities.team_all_servers_alias_v1={available:true,version:1,mention:'@@all',recipient_kind:'all_servers',max_recipients_per_message:64};return value}
test('Team aliases stay distinct, searchable by exact sigil, and stale rows cannot select after capability loss',async()=>{
  reset({health:aliasesHealth()});const original=fixture.client.teamNetworkGet
  fixture.client.teamNetworkGet=async(...args)=>{const value=await original(...args);if(args[1]==='/v1/health')value.capabilities.team_all_servers_alias_v1=aliasesHealth().capabilities.team_all_servers_alias_v1;return value}
  let selections=0
  const {renderer,props}=await renderPicker({onSelect(value){fixture.selected=value;selections++;return true}})
  try{
    assert.match(texts(renderer),/All server inboxes/);assert.match(texts(renderer),/@@bulletin/)
    const old=renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Reference All servers in My team').props.onPress
    await act(async()=>renderer.update(React.createElement(TeamTargetPicker,{...props,query:'@@bulletin'})))
    assert.equal(renderer.root.findAllByType('Pressable').filter(node=>node.props.accessibilityLabel==='Reference All servers in My team').length,0)
    await act(async()=>renderer.update(React.createElement(TeamTargetPicker,props)))
    await act(async()=>store.setState({health:health()}))
    await act(async()=>old());assert.equal(selections,0)
    await act(async()=>recipient(renderer).props.onPress());assert.equal(selections,1)
  }finally{await act(async()=>renderer.unmount())}
})

test('captured server row cannot select after same-profile recipient reload and empty discovery has working Refresh',async()=>{
  reset();let selections=0
  const {renderer}=await renderPicker({onSelect(){selections++;return true}})
  try{
    const old=recipient(renderer).props.onPress
    await act(async()=>{fixture.client.validationRevision++;store.setState({health:health()})})
    await act(async()=>old());assert.equal(selections,0)
    await act(async()=>recipient(renderer).props.onPress());assert.equal(selections,1)
  }finally{await act(async()=>renderer.unmount())}
  reset();const original=fixture.client.teamNetworkGet;let empty=true
  fixture.client.teamNetworkGet=async(...args)=>{const value=await original(...args);if(empty&&value.servers)value.servers=[];return value}
  const second=await renderPicker()
  try{assert.equal(byID(second.renderer,'team-target-refresh').length,1);empty=false;await click(second.renderer,'team-target-refresh');assert.ok(recipient(second.renderer))}
  finally{await act(async()=>second.renderer.unmount())}
})

test('active Antigravity (gemini) chat enables Run now on queued turns and Steer on live drafts',async()=>{
  const ranNow=[]
  const session={id:'chat',title:'AGY',backend:'gemini'}
  const queued={queued_id:'q-agy',session_id:'chat',prompt:'go on',file_ids:[],position:1}
  reset({
    sessions:[session],
    activeSessionIds:new Set(['chat']),
    health:{...health(),capabilities:{...health().capabilities,gemini_backend:{available:true,version:1}}},
    runtime:{backends:{gemini:{available:true,models:[{value:'gcp/google/gemini-4-argon',label:'Argon'}],efforts:[]}}},
    snapshots:{chat:{session,events:[],queuedTurns:[queued],files:[],hasMoreEvents:false,filesTotal:0}},
    runQueuedNow:async(...args)=>{ranNow.push(args);return true},
  })
  const renderer=await render()
  try{
    const runNow=renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Run queued message now')
    assert.ok(runNow)
    assert.equal(runNow.props.disabled,false)
    await act(async()=>runNow.props.onPress())
    assert.deepEqual(ranNow,[['chat','q-agy',1]])

    await type(renderer,'switch now')
    const steer=byID(renderer,'chat-send-now')[0]
    assert.ok(steer)
    assert.equal(steer.props.accessibilityLabel,'Steer current turn')
    assert.equal(steer.props.disabled,false)
    await act(async()=>steer.props.onPress())
    assert.equal(fixture.sends.length,1)
    assert.equal(fixture.sends[0][0],true)
    assert.equal(fixture.sends[0][2],'chat')
  }finally{await act(async()=>renderer.unmount())}
})

test('QueueShelf clears Run now spinner even if actionScopeCurrent flickers false while settling',async()=>{
  const session={id:'chat',title:'Cursor',backend:'cursor'}
  const queued={queued_id:'q-flicker',session_id:'chat',prompt:'continue',file_ids:[],position:1,paused:true,pause_reason:'stopped'}
  let resolveRun
  reset({
    sessions:[session],
    activeSessionIds:new Set(),
    snapshots:{chat:{session,events:[],queuedTurns:[queued],files:[],hasMoreEvents:false,filesTotal:0}},
    runQueuedNow:()=>new Promise(resolve=>{resolveRun=resolve}),
  })
  const renderer=await render()
  try{
    const findRunNow=()=>renderer.root.findAllByType('Pressable').find(node=>node.props.accessibilityLabel==='Run queued message now')
    assert.equal(findRunNow().props.disabled,false)
    let pressPromise
    await act(async()=>{pressPromise=findRunNow().props.onPress()})
    assert.equal(findRunNow().props.accessibilityState.busy,true)
    // Connection briefly drops when runQueuedNow settles and returns in the same batch before React commits a new actionScopeKey.
    await act(async()=>{
      store.setState({connected:false})
      resolveRun(false)
      await pressPromise
      store.setState({connected:true})
    })
    assert.equal(findRunNow().props.accessibilityState.busy,false,'Run now must not remain spinning after settling across a transient scope flicker')
    assert.equal(findRunNow().props.disabled,false,'Run now must be clickable again after settling')
  }finally{await act(async()=>renderer.unmount())}
})

test('routeCapacityReached treats max_routes: null as unbounded and chooseTarget catches @-prefixed target title errors',async()=>{
  resetRoutes({
    sessions:[
      {id:'chat',title:'Mobile',backend:'codex'},
      targetSession(),
      {id:'at-target',title:'@invalid',backend:'codex',folder:'Work'},
    ],
    agentRoutesBySession:{chat:{routes:[route()],max_routes:null}},
  })
  const renderer=await render()
  try{
    await type(renderer,'@')
    await act(async()=>{await new Promise(resolve=>setTimeout(resolve,290))})
    assert.equal(byID(renderer,'chat-route-capacity').length,0,'max_routes: null must not report capacity reached')
    assert.equal(byID(renderer,'chat-target-at-target')[0].props.disabled,false)
    await click(renderer,'chat-target-at-target')
    assert.equal(fixture.alerts.length,1)
    assert.equal(fixture.alerts[0][0],'Chat reference unavailable')
  }finally{await act(async()=>renderer.unmount())}
})

test('chat picker searches local/remote cwd and Hub server name',async()=>{
  resetCrossServer({
    patch:{
      sessions:[
        {id:'chat',title:'Mobile',backend:'codex'},
        {...targetSession(),cwd:'/Users/dev/local-repo'},
      ],
    },
  })
  fixture.crossServer.servers[1].chats=[remoteChat('hub-chat','Hub planning',{backend:'claude',cwd:'/srv/hub-code'})]
  fixture.crossServer.servers[2].chats=[remoteChat('l40-chat','GPU trainer',{cwd:'/data/vision-train'})]
  const {renderer,props}=await renderChatPicker()
  try{
    const listed=async query=>{await act(async()=>renderer.update(React.createElement(ChatTargetPicker,{...props,query})));return rowIDs(renderer)}
    assert.deepEqual(await listed('/Users/dev/local-repo'),['chat-target-target'])
    assert.deepEqual(await listed('/data/vision-train'),['chat-target-remote:l40-server:l40-chat'])
    assert.deepEqual(await listed('Hub'),['chat-target-remote:hub-server:hub-chat'])
  }finally{await act(async()=>renderer.unmount())}
})

test('persists @New agent replacement across session switch during creation, keeps target_label "New agent" on retry, and gates cross-server @New agent on crossServerAvailable',async()=>{
  const pendingCreate=deferred()
  resetCrossServer()
  fixture.client.createCrossServerChat=()=>pendingCreate.promise
  const chipText='@New agent · osmo_dev_l40'
  const newAgentRef={
    session_id:'new-agent',display_title_snapshot:'New agent · osmo_dev_l40',source_text_start:0,source_text_end:chipText.length,
    action:'route',grant_intent:true,target_kind:'new_agent',
    new_agent:{backend:'codex',model:null,effort:null,server_identity:'l40-server',folder:'Work',cwd:''},
  }
  store.setState({
    drafts:{chat:`${chipText} run benchmark`},
    chatReferencesBySession:{chat:[newAgentRef]},
  })
  const renderer=await render()
  try{
    let sendPromise
    await act(async()=>{sendPromise=byID(renderer,'chat-send')[0].props.onPress()})
    // Switch away to another session while createCrossServerChat is still in flight.
    await act(async()=>{store.setState({selectedSessionId:'target'})})
    await act(async()=>{pendingCreate.resolve({id:'remote-created-1',title:'run benchmark',backend:'codex'});await sendPromise})
    assert.deepEqual(store.getState().chatReferencesBySession.chat,[{
      session_id:'remote-created-1',display_title_snapshot:'New agent · osmo_dev_l40',source_text_start:0,source_text_end:chipText.length,
      action:'route',target_kind:'cross_server',target_server_identity:'l40-server',
    }],'created replacement reference must persist even after switching sessions')
  }finally{await act(async()=>renderer.unmount())}

  // Remount fresh composer (crossServerNamesRef is empty) and retry sending the restored cross-server New agent chip.
  store.setState({selectedSessionId:'chat'})
  const retryRenderer=await render()
  try{
    await act(async()=>{await byID(retryRenderer,'chat-send')[0].props.onPress()})
    assert.deepEqual(fixture.pairs,[{
      source_server_identity:'local-server',source_session_id:'chat',
      target_server_identity:'l40-server',target_session_id:'remote-created-1',target_label:'New agent',
    }])
  }finally{await act(async()=>retryRenderer.unmount())}

  // Cross-server @New agent must become unsupported when cross_server_mail_v1 is unavailable.
  resetRoutes({
    drafts:{chat:'@New agent · osmo_dev_l40 run benchmark'},
    chatReferencesBySession:{chat:[newAgentRef]},
  })
  const gatedRenderer=await render()
  try{
    assert.equal(byID(gatedRenderer,'chat-send')[0].props.disabled,true,'cross-server @New agent requires crossServerAvailable')
  }finally{await act(async()=>gatedRenderer.unmount())}
})

test('NewAgentSheet preserves user selections across background prop updates while open',async()=>{
  resetCrossServer()
  let renderer
  const baseProps={
    hosts:{servers:fixture.crossServer.servers.slice(1),localTag:'mac_mini'},
    backends:['codex','claude'],
    backend:'codex',
    model:null,
    effort:null,
    folder:'Work',
    currentCwd:'/srv/app',
    defaultCwd:'/srv',
    runtime:null,
    onCancel(){},
    onConfirm(){},
    onDidDismiss(){},
  }
  await act(async()=>{renderer=TestRenderer.create(React.createElement(NewAgentSheet,baseProps))})
  try{
    await act(async()=>byID(renderer,'new-agent-folder')[0].props.onChangeText('CustomLab'))
    await act(async()=>byID(renderer,'new-agent-cwd')[0].props.onChangeText('/data/custom'))
    assert.equal(byID(renderer,'new-agent-folder')[0].props.value,'CustomLab')
    // Background session folder/model update while sheet stays open must not reset drafts.
    await act(async()=>renderer.update(React.createElement(NewAgentSheet,{...baseProps,folder:'ChangedInBackground',model:'gpt-5-codex'})))
    assert.equal(byID(renderer,'new-agent-folder')[0].props.value,'CustomLab')
    assert.equal(byID(renderer,'new-agent-cwd')[0].props.value,'/data/custom')
    // Closing and reopening initializes fresh from current props.
    await act(async()=>renderer.update(React.createElement(NewAgentSheet,{...baseProps,hosts:null,folder:'ChangedInBackground'})))
    await act(async()=>renderer.update(React.createElement(NewAgentSheet,{...baseProps,folder:'ChangedInBackground'})))
    assert.equal(byID(renderer,'new-agent-folder')[0].props.value,'ChangedInBackground')
    assert.equal(byID(renderer,'new-agent-cwd')[0].props.value,'')
  }finally{await act(async()=>renderer.unmount())}
})
