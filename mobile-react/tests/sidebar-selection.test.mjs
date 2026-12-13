import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import assert from 'node:assert/strict'

const source = fs.readFileSync(path.resolve('src/components/Sidebar.tsx'), 'utf8')

test('sidebar list explicitly invalidates recycled rows when selection changes', () => {
  assert.match(source, /const listState = useMemo\(\(\) => \(\{ active, selected, openingSearchResultId \}\)/)
  assert.match(source, /<DraggableFlatList[\s\S]*?extraData=\{listState\}/)
  assert.match(source, /accessibilityState=\{\{ selected, disabled: opening \}\}/)
})

test('chat taps on both platforms stay on a plain native press target', () => {
  const rowPress = source.match(/const pressableRow = \(([\s\S]*?)\n  \)\n  \/\/ The chat identity/)?.[1] ?? ''
  assert.match(rowPress, /if \(!sessionScopeIsCurrent\(profileScope, session\.id\)\) return[\s\S]*?onPress\(\)/)
  assert.match(source, /onLongPress=\{welcome \? undefined : \(\) => onLift\(\(\) => menu\.current\?\.show\(\)\)\}/)
  assert.match(source, /if \(welcome\) return pressableRow/)
  assert.doesNotMatch(source, /from 'react-native-gesture-handler\/ReanimatedSwipeable'|<ReanimatedSwipeable|SwipeableMethods/)
  assert.doesNotMatch(source, /<MenuView[^>]*>\{pressableRow\}<\/MenuView>/)
})

test('folder headers show their chats\' status dots between the title and the count', () => {
  // One dot per kind present (waiting, running, unread), so a collapsed folder still says where to look.
  // The dots come from renderItem: the rows memo must not depend on `active` (it changes every health poll
  // and the rows' identity holds a dropped order).
  assert.match(source, /<FolderHeader\s*item=\{item\}\s*status=\{query\.trim\(\) \? \[\] : folderStatusKinds\(item\.sessions, active\)\}/)
  assert.match(source, /\{item\.title\}<\/Text>\s*\{status\.map\(kind => <View key=\{kind\} style=\{\[styles\.headerStatusDot, \{ backgroundColor: kind === 'waiting' \? colors\.orange : kind === 'running' \? colors\.green : colors\.blue \}\]\} \/>\)\}\s*<Text style=\{\[styles\.count/)
  assert.match(source, /\}, \[collapsed, folderOrder, groupChats, health\?\.server_identity, query, searchResults, sessions, surfaces, selected\]\)/)
})

test('chat and folder actions open from a long press on a collapsed sibling anchor, on both platforms', () => {
  // iOS draws the same Compose-style menu (material/MenuView.ios.tsx) instead of an action sheet.
  assert.match(source, /import \{ MenuView, type MenuAction, type MenuComponentRef \} from '\.\/material\/MenuView'/)
  assert.doesNotMatch(source, /ActionSheetIOS|openActionSheet|Platform\.OS === 'ios' \? openActionSheet/)
  assert.match(source, /<View style=\{styles\.sessionShell\}>\{pressableRow\}<MenuView ref=\{menu\} testID=\{`chat-actions-\$\{session\.id\}`\}/)
  assert.match(source, /<View style=\{styles\.folderHeaderShell\}>\{header\}<MenuView ref=\{menu\} testID=\{`folder-actions-\$\{item\.folder\}`\}/)
  assert.match(source, /onLongPress=\{!hasMenu \? undefined : \(\) => onLift\(\(\) => menu\.current\?\.show\(\)\)\}/)
  assert.match(source, /menuAnchor: \{ width: 0, justifyContent: 'flex-end', pointerEvents: 'none' \}/)
  // Compose only tracks a drawn (non-zero) anchor, so the trigger keeps a 1pt child.
  assert.match(source, /menuAnchorContent: \{ width: 1, height: 1 \}/)
  // Every sidebar menu (chat, folder, tab) opens from the collapsed anchor rather than wrapping its row.
  assert.equal(source.match(/style=\{styles\.menuAnchor\}><View style=\{styles\.menuAnchorContent\} \/><\/MenuView>/g)?.length, source.match(/<MenuView ref=\{menu\}/g)?.length)
  assert.doesNotMatch(source, /MoreHorizontal|AndroidMoreMenu/)
})

test('folder menus offer a new chat per backend that can start on this host, in that folder, on both platforms', () => {
  // The server supports Cursor everywhere; the menu lists it only while this host's Cursor CLI is ready.
  assert.match(source, /const chatBackends = useMemo\(\(\) => readyChatBackends\(health, runtime\), \[health, runtime\]\)/)
  assert.match(source, /\.\.\.backends\.map\(backend => \(\{ id: `new:\$\{backend\}`, title: `New \$\{backendLabel\(backend\)\} chat`, image: 'plus' \} satisfies MenuAction\)\),/)
  assert.match(source, /const backend = backends\.find\(value => id === `new:\$\{value\}`\)\s*if \(backend\) onNewChat\(backend\)/)
  assert.match(source, /onNewChat=\{backend => onNewChatIn\(item\.folder, backend\)\}/)
  assert.doesNotMatch(source, /new-claude|new-codex/)
})

test('every folder, General included, shows the same menu on both platforms', () => {
  // Both platforms render the one action list through MenuView, so the two cannot drift.
  assert.match(source, /if \(!hasMenu\) return header\n  return <View style=\{styles\.folderHeaderShell\}>\{header\}<MenuView ref=\{menu\}[^\n]*actions=\{actions\}/)
  assert.match(source, /\{ id: 'new-subfolder', title: 'New Subfolder', image: 'folder\.badge\.plus' \},\s*\{ id: 'rename', title: 'Rename Folder', image: 'pencil' \},\s*\.\.\.\(parent !== null \|\| destinations\.length \? \[\{ id: 'move-to', title: 'Move Folder To', image: 'folder', subactions: \[[\s\S]*?\] \} satisfies MenuAction\] : \[\]\),\s*\.\.\.\(canMoveUp \? \[\{ id: 'move-up', title: 'Move Folder Up', image: 'arrow\.up' \} satisfies MenuAction\] : \[\]\),\s*\.\.\.\(canMoveDown \? \[\{ id: 'move-down', title: 'Move Folder Down', image: 'arrow\.down' \} satisfies MenuAction\] : \[\]\),\s*\{ id: 'delete', title: 'Delete Folder', image: 'trash', attributes: \{ destructive: true \} \},\s*\]/)
  // Only the virtual sections go without a menu; General is an ordinary folder.
  assert.match(source, /const hasMenu = !\['Pinned', 'Archived'\]\.includes\(item\.folder\)/)
  assert.doesNotMatch(source, /movable|'General', 'Archived'\]/)
  // Move Folder acts on the rendered folder list, among the folders of one parent, and hides at the edges instead of disabling.
  assert.match(source, /const folders = useMemo\(\(\) => sidebarFolderOrder\(sessions, folderOrder\), \[folderOrder, sessions\]\)/)
  assert.match(source, /const siblings = folders\.filter\(entry => folderParent\(entry\) === folderParent\(folder\)\)/)
  assert.match(source, /canMoveUp=\{Boolean\(folderNeighbor\(item\.folder, 'up'\)\)\}\s*canMoveDown=\{Boolean\(folderNeighbor\(item\.folder, 'down'\)\)\}/)
  assert.doesNotMatch(source, /Move Folder (Up|Down)', image: '[^']*', attributes: \{ disabled/)
})

test('Rename Folder and Move Folder To rename the chats and tabs of the folder and of its subfolders, the order and the collapsed entries; a shared folder order gets the order first', () => {
  assert.match(source, /else if \(id === 'rename'\) onRename\(\)/)
  assert.match(source, /onRename=\{\(\) => renameFolder\(item\.folder\)\}/)
  // The prompt edits the folder's own name; the folder stays in its parent.
  assert.match(source, /const renameFolder = \(folder: string\) => \{[\s\S]*?promptText\(\{[\s\S]*?title: 'Rename folder',[\s\S]*?initialValue: folderOwnName\(folder\),[\s\S]*?confirmLabel: 'Rename',[\s\S]*?\}\)\.then\(value => \{[\s\S]*?if \(profileScopeIsCurrent\(scope\) && folderSegments\(value \?\? ''\)\.length\) void renameFolderTo\(scope, folder, folderPathIn\(folderParent\(folder\), value \?\? ''\)\)/)
  // Move Folder To keeps the folder's own name in the folder chosen, or at the top level.
  assert.match(source, /else if \(id === 'move-top'\) onMoveTo\(null\)\s*else if \(id\.startsWith\('move-into:'\)\) onMoveTo\(decodeURIComponent\(id\.slice\(10\)\)\)/)
  assert.match(source, /onMoveTo=\{destination => \{ void renameFolderTo\(profileScope, item\.folder, folderPathIn\(destination, folderOwnName\(item\.folder\)\)\) \}\}/)
  assert.match(source, /const destinations = folders\.filter\(folder => folder !== parent && !folderIsWithin\(folder, item\.folder\)\)/)
  // Both refuse an unchanged path, a path inside the folder and case-insensitive duplicates of another folder (Rename also a name without text); chats are matched by effective folder so General's empty-field chats move too.
  // The order of the steps is exercised in tests/sidebar-folder-order.test.tsx.
  assert.match(source, /const renameFolderTo = async \(scope: ProfileScope, from: string, to: string\) => \{[\s\S]*?const shown = sidebarFolderOrder\(state\.sessions, state\.folderOrder\)[\s\S]*?if \(folderIsWithin\(to, from\) \|\| shown\.some\(entry => !folderIsWithin\(entry, from\) && entry\.toLowerCase\(\) === to\.toLowerCase\(\)\)\) return[\s\S]*?const renamed = folderOrderAfterRename\(shown, from, to\)[\s\S]*?if \(shared && !await setFolderOrder\(renamed, scope\.profileGeneration\)\) return[\s\S]*?const chats = state\.sessions[\s\S]*?folderIsWithin\(session\.folder\?\.trim\(\) \|\| 'General', from\)\)[\s\S]*?updateSession\(session\.id, \{ folder: renamedFolder\(session\.folder\?\.trim\(\) \|\| 'General', from, to\) \}, scope\.profileGeneration\)[\s\S]*?updateSurface\(surface\.id, \{ folder: renamedFolder\(surface\.folder, from, to\) \}, scope\.profileGeneration\)[\s\S]*?const \[movedChats, movedTabs\] = await Promise\.all\(\[Promise\.all\(chats\), Promise\.all\(tabs\)\]\)[\s\S]*?if \(!profileScopeIsCurrent\(scope\) \|\| !movedChats\.every\(Boolean\) \|\| !movedTabs\.every\(Boolean\)\) return[\s\S]*?\/\/ load-bearing: renamed first, the folder subscriber re-adds the old name from a chat not yet moved\.\n\s*if \(!shared\) void setFolderOrder\(renamed, scope\.profileGeneration\)[\s\S]*?const collapsedNow = useAppStore\.getState\(\)\.collapsedFolders[\s\S]*?\.map\(entry => folderIsWithin\(entry, from\) \? renamedFolder\(entry, from, to\) : entry\)[\s\S]*?setCollapsedFolders\(collapsedAfter, scope\.profileGeneration\)/)
})

test('deleting a folder removes its subfolders too and sends their chats to its parent, or from a top-level folder to General, else the first other folder, without a confirmation prompt', () => {
  assert.match(source, /else if \(id === 'delete'\) onDelete\(\)/)
  assert.match(source, /onDelete=\{\(\) => deleteFolder\(item\.folder\)\}/)
  const deleteFolder = source.match(/const deleteFolder = \(folder: string\) => \{([\s\S]*?)\n  \}\n/)?.[1] ?? ''
  assert.match(deleteFolder, /const others = folders\.filter\(entry => !folderIsWithin\(entry, folder\)\)/)
  assert.match(deleteFolder, /const destination = parent === null\s*\? others\.includes\('General'\) \? 'General' : others\.length \? others\[0\] : folder === 'General' \? null : 'General'\s*: others\.find\(entry => folderPath\(entry\) === parent\) \?\? parent/)
  assert.match(deleteFolder, /const moving = sessions\.filter\(session => !isWelcomeSession\(session\.id\) && folderIsWithin\(session\.folder\?\.trim\(\) \|\| 'General', folder\)\)/)
  assert.match(deleteFolder, /if \(!destination && \(moving\.length \|\| movingTabs\.length\)\) \{\s*Alert\.alert\('Create another folder first', `The chats and tabs in “\$\{folder\}” need somewhere to go\.`\)\s*return\s*\}/)
  assert.match(deleteFolder, /updateSession\(session\.id, \{ folder: destination \}, scope\.profileGeneration\)/)
  assert.match(deleteFolder, /updateSurface\(surface\.id, \{ folder: destination \}, scope\.profileGeneration\)/)
  assert.match(deleteFolder, /!movedChats\.every\(Boolean\) \|\| !movedTabs\.every\(Boolean\)/)
  assert.match(deleteFolder, /setFolderOrder\(others, scope\.profileGeneration\)[\s\S]*?setCollapsedFolders\(collapsedNow\.filter\(entry => !folderIsWithin\(entry, folder\)\), scope\.profileGeneration\)/)
  assert.doesNotMatch(deleteFolder, /promptText|Alert\.alert\('Delete/)
})

test('closed chat rows fully cover their action surfaces', () => {
  assert.match(source, /backgroundColor: selected \? colors\.selected : pressed \? colors\.raised : colors\.background/)
  assert.match(source, /session: \{ minHeight: 51,[^}]*overflow: 'hidden' \}/)
  assert.match(source, /sessionInShell: \{ flex: 1 \}/)
})

test('ordinary chat selection opens the pane before timeline synchronization settles', () => {
  assert.match(source, /const selection = select\(session\.id, profileScope\.profileGeneration\)[\s\S]*?useAppStore\.getState\(\)\.selectedSessionId === session\.id[\s\S]*?onOpenChat\?\.\(\)[\s\S]*?void selection/)
  assert.doesNotMatch(source, /select\(session\.id, profileScope\.profileGeneration\)\.then\([\s\S]*?onOpenChat/)
})

test('selected chat has a persistent visual indicator', () => {
  assert.match(source, /selected \? <View pointerEvents="none" style=\{\[styles\.selectedIndicator/)
  // Zed marks the selected row with --surface-3 rather than an accent outline.
  assert.match(source, /backgroundColor: selected \? colors\.selected :/)
})

test('provider requests waiting for the user are unmistakable without polling', () => {
  assert.match(source, /const waitingSessionCount = useMemo\(\(\) => sessions\.filter\(sessionNeedsProviderInteraction\)\.length, \[sessions\]\)/)
  assert.match(source, /waiting \? `\$\{runtimeSummary\(session, runtime\)\} · waiting for you`/)
  assert.match(source, /const waitingProviderName = session\.backend === 'claude' \? 'Claude' : 'Codex'/)
  assert.match(source, /accessibilityLabel=\{`\$\{pendingInteractionCount\} \$\{waitingProviderName\} \$\{pendingInteractionCount === 1 \? 'request' : 'requests'\} waiting for you`\}/)
  assert.match(source, /style=\{\[styles\.waitingBadge, \{ backgroundColor: colors\.orange \}\]\}/)
  assert.match(source, />\{waitingSessionCount\} waiting<\/Text>/)
  assert.doesNotMatch(source, /setInterval|setTimeout\([^)]*codex|pollCodex/i)
})

test('renaming a chat is offered on both platforms and shares one prompt/update path', () => {
  assert.match(source, /const requestRename = \(\) => \{[\s\S]*?promptText\(\{[\s\S]*?title: 'Rename Chat',[\s\S]*?initialValue: session\.title,[\s\S]*?confirmLabel: 'Rename',[\s\S]*?\}\)\.then\(value => \{[\s\S]*?if \(!sessionScopeIsCurrent\(scope, session\.id\)\) return[\s\S]*?const name = value\?\.trim\(\)[\s\S]*?if \(name && name !== session\.title\) void update\(session\.id, \{ title: name \}, scope\.profileGeneration\)/)
  assert.match(source, /else if \(id === 'rename'\) requestRename\(\)/)
  assert.match(source, /\{ id: 'rename', title: 'Rename Chat', image: 'pencil' \}/)
  assert.match(source, /promptText: \(options: TextPromptOptions\) => Promise<string \| null>/)
})

test('Archived starts collapsed on every launch and its expansion is not persisted', () => {
  assert.match(source, /const \[archivedExpanded, setArchivedExpanded\] = useState\(false\)/)
  assert.match(source, /if \(!archivedExpanded\) next\.add\('Archived'\)/)
  // Toggling Archived flips session state instead of writing the persisted collapsed list.
  assert.match(source, /if \(item\.folder === 'Archived'\) \{ setArchivedExpanded\(expanded => !expanded\); return \}/)
  assert.match(source, /next\.delete\('Archived'\)/)
})

test('a long press lifts a chat or folder for dragging and still opens its menu when let go in place', () => {
  assert.equal(source.match(/onLift=\{openMenu => lift\(openMenu, drag\)\}/g)?.length, 4)
  // Tab rows lift like chats, and every row offers a grip that lifts it at once.
  assert.match(source, /onLongPress=\{\(\) => onLift\(\(\) => menu\.current\?\.show\(\)\)\}/)
  assert.equal(source.match(/<DragHandle onDragStart=\{onDragStart\} \/>/g)?.length, 2)
  assert.match(source, /onPressIn=\{onDragStart\}/)
  assert.match(source, /if \(from === to\) \{ openMenu\?\.\(\); return \}/)
  assert.match(source, /onPlaceholderIndexChange=\{\(\) => \{ liftedMenu\.current = null \}\}/)
})

test('the draggable-flatlist patch is registered: a lifted row stays put until the pan gesture moves it, and a release in place resets the drag', () => {
  // Unpatched, a row lifted within 30 dp of the list edge (a long press on the last
  // visible row) scrolled the list at once: the row drifted, its menu was cancelled
  // and a release dropped it elsewhere.
  const workspace = fs.readFileSync(path.resolve('pnpm-workspace.yaml'), 'utf8')
  assert.match(workspace, /react-native-draggable-flatlist@4\.0\.3: patches\/react-native-draggable-flatlist@4\.0\.3\.patch/)
  const patch = fs.readFileSync(path.resolve('patches/react-native-draggable-flatlist@4.0.3.patch'), 'utf8')
  assert.match(patch, /^\+\s+const dragIsMoving = panGestureState\.value === GestureState\.ACTIVE;$/m)
  assert.match(patch, /^\+\s+cellIsActive &&\n\+\s+dragIsMoving\n/m)
  // Before the finger moves, a lifted row cut off by the edge is not constrained into view either.
  assert.match(patch, /^\+\s+isTouchActiveNative\.value &&\n\+\s+panGestureState\.value === GestureState\.ACTIVE\n\+\s+\? constrained - activeCellOffset\.value/m)
  // A release in place resets the drag state, or the next lift reports a stale placeholder change and loses its menu.
  assert.match(patch, /^\+\s+if \(from === to\) reset\(\);$/m)
  // heldTanslate clears even when onCellLayout does not fire (mid-drag data change, cancel, release in place, refused drop).
  assert.match(patch, /^\+\s+if \(activeKey && !isWeb\) \{$/m)
  assert.match(patch, /^\+\s+heldTanslate\.value = 0;$/m)
  // Cancelled gestures and touches reset drag state cleanly instead of leaving rows wedged or committing stale drops.
  assert.match(patch, /^\+\s+if \(evt\.state === GestureState\.CANCELLED\) \{$/m)
  assert.match(patch, /^\+\s+\.onFinalize\(\(evt\) => \{$/m)
  assert.match(patch, /^\+\s+\.onTouchesCancelled\(\(\) => \{$/m)
})

test('Android drag handle keeps its hit target clear of the right-edge back gesture zone and does not drag search results', () => {
  assert.match(source, /const startHandleDrag = \(drag: \(\) => void\) => \{[\s\S]*?if \(query\.trim\(\)\) return[\s\S]*?liftedMenu\.current = null[\s\S]*?drag\(\)/)
  assert.match(source, /hitSlop=\{\{ top: 12, bottom: 12, left: 10, right: Platform\.OS === 'android' \? 0 : 6 \}\}/)
  assert.match(source, /marginRight: Platform\.OS === 'android' \? 6 : 0/)
})

test('a refused drop is drawn once, then undone, and a held order lasts only for its rows', () => {
  // draggable-flatlist resets a dropped row only when the key order changes.
  assert.match(source, /setDropped\(\{ base: rows, data, refused: !drop \}\)\s*if \(!drop\) return/)
  assert.match(source, /if \(!dropped\?\.refused\) return\s*const undo = setImmediate\(\(\) => setDropped\(null\)\)/)
  assert.match(source, /const listData = dropped\?\.base === rows \? dropped\.data : rows/)
})

test('a dropped tab reorders among tabs and moves to the folder above it', () => {
  assert.match(source, /if \(moved\.kind === 'surface'\) \{/)
  assert.match(source, /const ids = data\.flatMap\(row => row\.kind === 'surface' \? \[row\.surface\.id\] : \[\]\)/)
  assert.match(source, /if \(folderChanged\) \{\s*const movedOk = await updateSurface\(moved\.surface\.id, \{ folder \}, profileScope\.profileGeneration\)\s*if \(!movedOk\) return\s*\}\s*if \(orderChanged\) await reorderSurfaces\(ids, profileScope\.profileGeneration\)/)
})
