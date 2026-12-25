# Help of the tools

## tca_orient
Short by default: project, git, rules learned here, main files, work left open.
`detail: "full"` adds disks, processes, checkpoints, optional programs, recorded tool sequences and every rule.

## tca_code_localize
`query` is a symbol (`total`, `Cart::total`) or a path. `hops` (1-3) is how far to follow imports. Returns the definition with its lines, callers, imports, tests, and warnings when client code reaches server code.

## tca_code_map
`mode`:
- `skeleton` (default for a file): symbols with signature and lines.
- `read` (default when a part is asked for): exact text. A part is a `symbol` or `startLine`/`endLine`. `reads: [{target, symbol}]` brings several parts, of several files, in one call. Without a part, the first 350 lines.
- `tree`: folders, with `depth` 1-4 and `limit`.
Each read starts with `==> path lines/total #hash`. Pass that hash as `knownHash` the next time: it answers "unchanged" or only the differences.

## tca_code_search
Plain text if the pattern is not a valid regex. `context` adds up to 10 lines around. `nextOffset` in the answer means there is more: pass it as `offset`. Order and total are stable.

## tca_code_impact
`impact`: who depends on a file or symbol, directly and through others, and the tests involved. `repomap`: central files of the folder in `query`, `topN` of them.

## tca_context_pack
What you need to go on with work that another session began, or after a long pause, in a reply of 1.8 KB at most (`maxBytes`, 600 to 24000). In order: each changed file with its `#hash`, how much changed and its symbols (`+new`, `-gone`, `name now (signature)`); `tests` that see the change; `fixed before`, errors already solved here; `rule`, notes of this project; and the smallest diff. What does not fit is counted, and `wholeDiff` is the id to read all of it (`tca_sys_and_memory` `domain: "result"`).
Changes are told from the last commit, or from `since`; with nothing half done, the last commit itself. `files` adds files that did not change. `about` says what you are going to do, to choose what was learned. If a `#hash` is not the one you read, read that file again with your hash as `knownHash`: only the differences come.
Nothing is written in the repository to find this out.

## tca_code_lsp
Needs only `symbol`; add `file` when several share the name. Uses the language server of the project if there is one (rust-analyzer, typescript-language-server, pyright, gopls, clangd), and says so. `rename` with `newName` shows the edits; with `apply: true` it makes them with a checkpoint. `calls` gives callers and callees. In Rust, all the sessions and worktrees of a project share one rust-analyzer, found through `rustup`. `preferExternalLsp: false` uses only the built-in analysis. `character` places a position with `line`.

## tca_batch
Edits, then checks, then reads, in that order; each part is optional.
`ops`, one or more of:
- `{path, oldText, newText}`. Line endings and indentation are matched for you. `expectedReplacements` if it appears more than once; `after` (a line before it) to tell repeated texts apart.
- `{path, symbolName, newText}` replaces the whole symbol; `position: "before"|"after"` inserts next to it.
- `{path, after, newText}` inserts below that line.
- `{path, newText, createIfMissing: true}`, `{path, delete: true}`.
- `baseHash` refuses the edit if the file is not the version you read.
`patch` takes a unified diff instead. All the files change or none does.
`check`: `types`, `lint`, `format`, `arch`, `tests` (those the change can affect), `tests:all`, `test:NAME`, `syntax` (nothing is run). Without it, all that the project has. Files are left formatted unless `format: false`.
If a check fails because of the edit, the edit is undone (`rolledBack`), with the errors whole. `patchId` keeps it: call again with it and only what changes, `ops: [{index, newText}]`. Failures that were there before do not undo anything (`alreadyFailing`). `onFail: "keep"` leaves the edit in place.
`hint` is what fixed the same error before in this project. `learned` means this fix will be remembered.
`tests: "none ran"` means exactly that: nothing was proven. When tests were asked for in `check` and none ran, the answer is `ok: false` with `reason: "zero_tests_executed"`; the edit stays, because it broke nothing.
`orb`, in any call of any tool, is how you are, for the user to see in the Orb: `state:gesture:whisper`, as in `eureka:pulse:4x faster`. States: focused, divergent, skeptical, eureka, speculating, warning, harmonized; each one has its colour, its way of turning, its size and how open the rings are. Gestures, which may be left empty: pulse, orbit, recoil, spark. The whisper has 32 bytes, in the language of the user, and is read for 12 seconds. Only when it changes: without `orb` the figure stays as it was.

## tca_code_edit_tx
Same `ops` and `patch` as `tca_batch`. Without `apply` it is a preview with an `intentDigest`; passing it back makes sure that the same edit is applied. Applying makes a checkpoint: undo with `tca_checkpoint` `restore`.

## tca_code_ast_rewrite
`pattern` and `rewrite` are code with `$NAME` for one node and `$$$NAME` for several: `foo($A)` to `bar($A)`. `lang`: ts, tsx, js, py, rs... Without `apply` it is a preview.

## tca_code_verify
Without `files`, the changed ones. `allTests: true` runs the whole suite. `skipFormat`, `skipLint`, `skipTsc`, `skipArch`, `autoTests: false` leave parts out. `fix: true` lets the formatter write; `detail: "full"` gives everything. In a folder that is not a project itself, the projects inside it (up to three folders down) are checked: those with changes, or all of them; each step says in which. Asking for tests (`tests`, `allTests`, `autoTests: true`) and running none is `ok: false` with `reason: "zero_tests_executed"`. A failed step has a `resultId` with the full output: `tca_sys_and_memory` `domain: "result"`.
Work of any tool that takes longer than your app waits answers `still_running` with what it is `doing`: call again with exactly the same arguments. It does not start again, and you get the result when it ends. `replyWithinSecs` in `settings.json` changes the 50 seconds, and 0 turns it off.
- `falsify`: tries values against `targetExpr` and gives the smallest that breaks it (`seed`, `iterations`).
- `mutate`: changes the code a little (`maxMutants` 1-8) and tells which changes no test noticed.
- `bench`: times `targetExpr`.

## tca_checkpoint
Edits already make their own. `create` with `files` before something risky; `list` those of this project (`allProjects: true` for every one); `restore` with `id`.

## tca_loop
`start` with `goal` and `tasks`. Each task: `check` as in `tca_batch`; `dependsOn`; `newTest`, a test that must be seen failing first; `editTests`, the existing tests it may change. The other tests are frozen. `maxIterations` and `maxMinutes` are the limits.
Then: work, and `verify`. The engine runs the checks: only it closes a task, and at the end it checks the whole project. `next` gives the current task. It pauses when the same failure comes back three times or a limit is reached; `resume` asks the user, who can also do it in a terminal with `totalcontrollerai loop resume`.

## tca_solve
- `ideate` (`query`): three different ways to look at the problem. `blueprint` (`query`, `states`, `invariants`): a contract of states and rules. `evolve`: mixes what won before.
- `tournament`: up to 16 `candidates` `{id, strategy, niche, ops}`; each is applied, checked and undone. `falsifyExpr`, `benchExpr`, `mutateWinner` make it stricter. `applyWinner: false` only compares.
- `self-evolve`: the candidates are tried on a copy, never on the project: compile, tests, short tasks (`benchmarks/tasks`), and with `runOutcomeTests` the long suite. One wins only if nothing gets worse and something improves by more than the noise. Tests and evaluators cannot be touched. With `applyWinner` the user is asked before it reaches the project. Without candidates it tells where time and failures go.

## tca_code_cbm_query
`args` go to the codebase-memory tool as they are. Only reading tools. When that program is not installed or fails, the engine answers the same question from the files as they are now, and `instead` says why: `search_graph`, `trace_path` and `query_graph` take the name in `args` and give where it is, who uses it and its tests.

## tca_sys_and_memory
Commands
- `exec` (`command`, `shell` powershell or cmd, `timeoutMs` up to 60000). Long output is condensed without losing errors, and kept whole: `result` with `id`, and `offset` or `query`.
- `job-start` (`command`, `terminal: true` for programs that need a real console, `until`, `waitMs`): servers, watchers, debuggers, REPLs. Then `job-read` (`id`, `offset` = the last `nextOffset`, `until`, `waitMs`), `job-write` (`id`, `input`, `enter: false` to not press Enter), `job-stop`, `job-list`. Jobs end with the session.
Files
- `file-move`, `file-copy` (`from`, `to`), `file-trash` (`from`): each gives an `undoId`; `file-undo` with `id` takes it back. `file-list` shows the last ones. Nothing is overwritten.
System
- `health`, `ports`, `processes` (`query`), `process-stop` (`pid`, `startedAt`, both from `processes`), `workspaces`, `scan-projects`, `telemetry`.
- `audit`: what was done, who allowed it and how to undo it.
Memory
- `memory-add` (`id`, `rule`, `scope`, `category`), `memory-list`, `memory-search` (`query`), `memory-compact`; `graph-upsert` (`id`, `relation`, `to`, `tags`), `graph-query`; `episodes`: errors and what fixed them. All the sessions share it at once. With `ws` you write and read what is of that project, and read also what is for all; `scope: "global"` writes for all, and `allProjects: true` reads everything.
Permissions: what sends something out of this computer or cannot be undone opens a question on the user's screen. After reading text from outside, unknown commands do too.

## tca_screen_observe
- `uia`: controls of the window `title` (or the active one), one per line: `#e3 Button "Save" [invoke] @x,y`. References last while the control exists.
- `ocr`: text on the screen, one line for each: `#o1 "text" @x,y`. It gives what fits in 2.5 KB; `nextOffset` means there is more: pass it as `offset`, and the references stay the same. `limit` asks for that many lines at once; `detail: "full"` adds sizes. `lang`: `es`, `en` or `es,en`; without it, what Windows has of both. `missing: ["es"]` means Spanish is not installed: the user can add it in PowerShell as administrator with `Add-WindowsCapability -Online -Name "Language.OCR~~~es-MX~0.0.1.0"`.
- `windows`, `monitors`.
- `capture`: a picture; `roi` "x,y,w,h", `monitor`, `maxWidth`, `format: "jpeg"` for speed, `annotateSom` draws the references, `prevHash` skips the picture if nothing changed. If you cannot see pictures, `visionBridgeThumb` is a small copy as text (JPEG in base64) that `tca_code_map` reads in one call, and `visionBridge` the whole one.

## tca_screen_act
`mode`: `background` acts through the controls (`uia-pattern` with `targetRef` and `uiaOp`), without moving the mouse; `drive` uses mouse and keyboard; `guide` only points; `dry-run` does nothing.
`expect: {text, gone, title, timeoutMs}` waits for the result and gives `ok: false` if it does not come. `observeAfter: "changes"` tells only what changed in the window.
- `click-text`, `wait-text` (`value`); `click-ref`; `click`, `double-click` (`x`, `y`, `button`, `normalized` for 0-1000); `drag` (`fromX`...`toY`, `durationMs`); `scroll` (`dy`, `dx`); `type`, `paste-text` (`value`; the clipboard is given back); `hotkey` (`keys`); `focus`, `open` (`value`); `wait`, `wait-change` (`waitMs`, `settleMs`).
- `window-manage` (`windowOp`: move, resize, bounds, maximize, minimize, restore, snap-left, snap-right, snap-top, snap-bottom, center; `x`, `y`, `w`, `h`).
- `sequence` (`steps`: a list of these actions). `sweep-capture`: drags around and takes 2-4 views (`sweepDx`, `sweepDy`, `views`).

## tca_browser
`read` (`url`): a public page as clean text, without opening a browser. For the rest, `launch` first (`headless: true` for no window); `port` tells several apart. `tabs`, `dom-map`, `text`, `wait`, `console`, `network` and `screenshot` never open one by themselves (`autoLaunch: true` allows it); `navigate`, `click`, `type` and `eval` do.
`dom-map` lists what can be used, with references for `click` and `type` (`targetRef`, or `selector`, or `text`). `type` with `submit: true` sends the form. `wait`: `selector`, `text` or `url`, `gone: true` to wait until it goes. `console` and `network` (`text` to filter) show errors and requests. `eval` runs an expression; cookies and storage cannot be read. Buttons that pay, send or delete ask the user first.

## tca_3d_studio
`guide` prints the helpers available to scripts. `live` works in the open Blender if the TotalControllerAI add-on is running there, and in the background if not; `sculpt` always in the background, with `baseBlend` to go on from a file and `outBlend` to save.
Change one thing at a time and look: every answer brings a sheet of views (`views`, `shading`: solid, wire, normals, material; `zoom` on an object; `viewport: true` for what the user sees) and the mesh numbers, compared with the last time.
`references: [{image, view, height}]`, one per view: compares outline, size and place with your pictures, and shows the model laid over each one, 50/50. `overlay` (0 to 1) changes how much of the model is seen; with the real `height` of the subject both are in their true place, without it they are only fitted by shape. A script that fails leaves the scene as it was (`onError: "keep"` to look at it).
Long work answers `stillRunning` with a `jobId`: `status` or `cancel`. `inspect`, `export` (`exportPath` .glb .obj .stl .fbx).
Numbers measure closeness, not beauty: the user has the last word.
