// 运行 node --test ui/src/migration-ui.test.cjs。仅调用模拟 IPC，使用合成任务。
const assert = require('node:assert/strict');
const path = require('node:path');
const { test } = require('node:test');
const fs = require('node:fs');
const ts = require('typescript');
const react = require('react');
const jsx = require('react/jsx-runtime');
const ssr = require('react-dom/server').renderToStaticMarkup;
const slots = [];
const fiberSlots = new Map();
let activeSlots = slots;
const effects = [];
const events = {};
const eventHandlers = new Map();
const fiberStateMeta = new WeakMap();
const calls = [];
let hookIndex = 0;
let nodes = [];
let html = '';
let tasks = [];
let inventoryTasks = [];
let target = 'openai';
let hold;
let resolvePreview;
let nextEnqueueCount;
let enqueueProviderChangeMock = null;
let migrationOptionsMock = null;
let unifiedScanMock = null;
let appInfoMock = null;
let taskDetailMock = null;
let balancesMock = null;
let deleteKeyMock = null;
let validationMock = null;
let imageListMock = null;
let repairHistoryPageMock = null;
let imageSlimSubmitMock = null;
let secretPoolStore = {};
let deleteKeyFailIds = new Set();
let queue = { queue: null, codex_running: true, executing: false };
const records = [
    { threadId: 'rec-done', kinds: { migration: true }, outcome: 'done', elapsedMs: 0, details: ['migrated'] },
    { threadId: 'rec-skipped', kinds: { migration: true }, outcome: 'skipped', elapsedMs: 57, details: ['skipped'] },
    { threadId: 'rec-normal', kinds: { model: true }, outcome: 'done', details: ['model repaired'] }
];
const mocks = {
    react: {
        useState(initial) {
            const cur = activeSlots;
            const index = hookIndex++;
            if (!(index in cur)) cur[index] = typeof initial === 'function' ? initial() : initial;
            const setState = (value) => {
                if (!getSlotMeta(cur).alive) return;
                cur[index] = typeof value === 'function' ? value(cur[index]) : value;
            };
            return [cur[index], setState];
        },
        useMemo(fn, deps) {
            const cur = activeSlots;
            const index = hookIndex++;
            if (!cur[index] || deps.some((value, i) => value !== cur[index][i])) cur[index] = { value: fn(), deps };
            return cur[index].value;
        },
        useRef(initial) {
            const cur = activeSlots;
            const index = hookIndex++;
            return cur[index] ??= { current: initial };
        },
        useCallback(fn, deps) {
            const cur = activeSlots;
            const index = hookIndex++;
            if (!cur[index] || deps.some((value, i) => value !== cur[index].deps[i])) {
                cur[index] = { fn, deps };
            }
            return cur[index].fn;
        },
        useEffect(fn, deps) {
            const cur = activeSlots;
            const index = hookIndex++;
            const meta = getSlotMeta(cur);
            meta.effectIndices.add(index);
            const nextDeps = deps ?? null;
            const prev = cur[index];
            const changed = !prev || !nextDeps || !prev.deps || prev.deps.length !== nextDeps.length ||
                nextDeps.some((value, i) => value !== prev.deps[i]);
            if (changed) effects.push(() => runEffectSlot(cur, index, fn, nextDeps));
        },
    },
    '@tauri-apps/api/core': { invoke: async (cmd, args) => {
            calls.push({ cmd, args });
            switch (cmd) {
                case 'get_config': return { config: { ...loadTsModule(path.join(__dirname, 'types.ts')).emptyConfig, entries: {} }, source: 'test' };
                case 'get_entry_api_key_statuses': return { statuses: {} };
                case 'get_aggregated_models': return { models: [], multi_agent_note: '' };
                case 'get_compat_report': return null;
                case 'get_app_info':
                    if (appInfoMock) return appInfoMock();
                    return {};
                case 'get_status':
                case 'get_runtime_info': return {};
                case 'get_balances':
                    if (balancesMock) return balancesMock();
                    return { routes: [] };
                case 'get_auto_repair_queue': return queue;
                case 'scan_unified':
                    if (unifiedScanMock) return unifiedScanMock(args);
                    return { default_model: 'selected-model', default_provider: target, tasks };
                case 'enqueue_unified_repairs': {
                    if (hold)
                        await hold;
                    const enqueued = nextEnqueueCount ?? args.threadIds.length;
                    nextEnqueueCount = undefined;
                    return { enqueued };
                }
                case 'enqueue_image_slim': return { enqueued: args.threadIds.length, skipped: [] };
                case 'execute_auto_repair_now': return { done: 0, failed: 0, skipped: 1 };
                case 'cancel_auto_repair_item': return { cancelled: true };
                case 'preview_migration': return new Promise(resolve => { resolvePreview = resolve; });
                case 'get_repair_history': return { records };
                case 'get_repair_history_page': {
                    if (repairHistoryPageMock) return repairHistoryPageMock(args);
                    const s = args?.start ?? 0;
                    const lim = args?.limit ?? 30;
                    const slice = records.slice(s, s + lim);
                    return { records: slice, viewId: 1, nextStart: s + lim < records.length ? s + lim : null, total: records.length };
                }
                case 'scan_repair_backups': return { totalCount: 0, totalBytes: 0, matchCount: 0, matchBytes: 0, entries: [] };
                case 'list_codex_tasks': return {
                    tasks: inventoryTasks,
                    codex_running: queue.codex_running,
                    default_provider: target,
                    default_model: 'selected-model',
                    registered_providers: [{ id: 'openai', name: 'OpenAI', isActive: target === 'openai' }],
                };
                case 'manage_codex_tasks': return {
                    outcomes: args.threadIds.map((id) => ({ threadId: id, status: 'done', error: null, backupPath: null })),
                };
                case 'export_tasks_report': return 'report.json';
                case 'get_codex_task_detail':
                    if (taskDetailMock) return taskDetailMock(args);
                    return { summary: inventoryTasks.find((t) => t.threadId === args?.threadId) ?? inventoryTasks[0], shardFiles: [], staleRoots: [], lineageBreaks: [], replayError: null };
                case 'get_migration_target_options':
                    if (migrationOptionsMock) return migrationOptionsMock(args);
                    return { targetProvider: args?.targetProvider ?? target, defaultModel: 'selected-model', candidateModels: ['selected-model'], missingKeyWarning: null, sourceNote: '' };
                case 'validate_subagent_migration':
                    if (validationMock) return validationMock(args);
                    return { threadId: args.threadId, targetProvider: args.targetProvider, targetModel: args.targetModel, status: 'failed', canApprove: false, originalUnchanged: true, startedAt: '2026-01-01 10:00:00', finishedAt: '2026-01-01 10:00:01', steps: [] };
                case 'approve_subagent_migration': {
                    if (queue.queue) {
                        const ids = new Set(args.threadIds);
                        queue = { ...queue, queue: { ...queue.queue, items: queue.queue.items.map((item) => ids.has(item.threadId) ? { ...item, requiresValidation: false } : item) } };
                    }
                    events['auto-repair-changed']?.();
                    return { approved: args.threadIds.length };
                }
                case 'enqueue_provider_change':
                    if (enqueueProviderChangeMock) return enqueueProviderChangeMock(args);
                    return { enqueued: args.threadIds.length, skipped: [] };
                case 'enqueue_cwd_repair': return { enqueued: args.threadIds.length, skipped: [] };
                case 'pick_directory': return 'C:\\Work';
                case 'list_thread_images':
                    if (imageListMock) return imageListMock(args);
                    return { threadId: args.threadId, items: [], nextCursor: null, sourceFingerprint: 'fp-default', writable: true };
                case 'enqueue_image_slim_selection':
                    if (imageSlimSubmitMock) return imageSlimSubmitMock(args);
                    return { enqueued: 1, skipped: [] };
                case 'get_entry_key_statuses': {
                    const prefix = args.entryKey + '::';
                    return Object.keys(secretPoolStore)
                        .filter(k => k.startsWith(prefix))
                        .map(k => ({ keyId: k.slice(prefix.length), configured: true, masked: secretPoolStore[k] }));
                }
                case 'set_entry_api_key':
                    secretPoolStore[args.entryKey + '::' + args.keyId] = '***' + args.apiKey.slice(-4);
                    return { ok: true };
                case 'delete_entry_api_key':
                    if (deleteKeyMock) return deleteKeyMock(args);
                    if (deleteKeyFailIds.has(args.keyId)) throw '删除密钥被拒';
                    delete secretPoolStore[args.entryKey + '::' + args.keyId];
                    return { ok: true };
                default: throw new Error('Unexpected IPC ' + cmd);
            }
        } },
    '@tauri-apps/api/event': {
        listen: async (key, fn) => {
            let set = eventHandlers.get(key);
            if (!set) {
                set = new Set();
                eventHandlers.set(key, set);
            }
            set.add(fn);
            const bucket = set;
            if (!events[key]) {
                events[key] = (arg) => { for (const h of [...bucket]) h(arg); };
            }
            return () => {
                bucket.delete(fn);
                if (bucket.size === 0 && eventHandlers.get(key) === bucket) {
                    eventHandlers.delete(key);
                    if (events[key]) delete events[key];
                }
            };
        },
    },
    'react/jsx-runtime': jsx,
    './App.css': {},
    './UsageDialog': {},
};
// 展开组件以触发 React 回调并检查渲染文本。模拟层不会打开原生窗口。
function getSlotMeta(cur) {
    let meta = fiberStateMeta.get(cur);
    if (!meta) {
        meta = { alive: true, effectIndices: new Set() };
        fiberStateMeta.set(cur, meta);
    }
    return meta;
}
function cleanupFiberSlots(cur) {
    const meta = getSlotMeta(cur);
    if (!meta.alive) return;
    meta.alive = false;
    for (const idx of meta.effectIndices) {
        const rec = cur[idx];
        if (rec && typeof rec.cleanup === 'function') {
            const clean = rec.cleanup;
            rec.cleanup = undefined;
            clean();
        }
    }
}
function runEffectSlot(cur, index, fn, nextDeps) {
    const meta = getSlotMeta(cur);
    if (!meta.alive) return;
    const prev = cur[index];
    if (prev && typeof prev.cleanup === 'function') {
        const clean = prev.cleanup;
        prev.cleanup = undefined;
        clean();
    }
    if (!getSlotMeta(cur).alive) return;
    cur[index] = { deps: nextDeps, cleanup: undefined };
    const cleanup = fn();
    if (getSlotMeta(cur).alive && cur[index]) {
        cur[index].cleanup = typeof cleanup === 'function' ? cleanup : undefined;
    }
}
function patchReactHooks(overrides) {
    const prev = {};
    for (const key of Object.keys(overrides)) {
        prev[key] = mocks.react[key];
        mocks.react[key] = overrides[key];
    }
    let restored = false;
    return () => {
        if (restored) return;
        restored = true;
        for (const key of Object.keys(prev)) mocks.react[key] = prev[key];
    };
}

const moduleCache = new Map();
function loadTsModule(filePath) {
    const resolved = path.resolve(filePath);
    if (moduleCache.has(resolved)) return moduleCache.get(resolved).exports;
    const mod = { exports: {} };
    moduleCache.set(resolved, mod);
    const { outputText: code } = ts.transpileModule(fs.readFileSync(resolved, 'utf8'), {
        compilerOptions: {
            jsx: ts.JsxEmit.ReactJSX,
            target: ts.ScriptTarget.ES2022,
            module: ts.ModuleKind.CommonJS,
        },
    });
    const localRequire = (key) => {
        if (Object.hasOwn(mocks, key)) return mocks[key];
        if (key.startsWith('.')) {
            const base = path.resolve(path.dirname(resolved), key);
            for (const cand of [base, base + '.tsx', base + '.ts']) {
                if (fs.existsSync(cand) && fs.statSync(cand).isFile()) return loadTsModule(cand);
            }
        }
        throw new Error('Unexpected module ' + key);
    };
    new Function('require', 'exports', 'setInterval', code)(localRequire, mod.exports, () => 1);
    return mod.exports;
}
const out = loadTsModule(path.join(__dirname, 'App.tsx'));
let rootOverride = null;
function resetAppHarness() {
    for (const compSlots of [...fiberSlots.values()]) cleanupFiberSlots(compSlots);
    cleanupFiberSlots(slots);
    for (const key of Object.keys(events)) delete events[key];
    eventHandlers.clear();
    fiberSlots.clear();
    slots.length = 0;
    effects.length = 0;
    activeSlots = slots;
    hookIndex = 0;
    queue = { queue: null, codex_running: true, executing: false };
    tasks = [];
    inventoryTasks = [];
    target = 'openai';
    hold = undefined;
    resolvePreview = undefined;
    nextEnqueueCount = undefined;
    rootOverride = null;
    enqueueProviderChangeMock = null;
    migrationOptionsMock = null;
    unifiedScanMock = null;
    appInfoMock = null;
    taskDetailMock = null;
    balancesMock = null;
    deleteKeyMock = null;
    validationMock = null;
    imageListMock = null;
    repairHistoryPageMock = null;
    imageSlimSubmitMock = null;
    secretPoolStore = {};
    deleteKeyFailIds = new Set();
    calls.length = 0;
}
async function renderElement(factory) {
    for (const compSlots of [...fiberSlots.values()]) cleanupFiberSlots(compSlots);
    fiberSlots.clear();
    cleanupFiberSlots(slots);
    slots.length = 0;
    effects.length = 0;
    rootOverride = factory;
    render();
    await tick();
}
function render() {
    activeSlots = slots;
    hookIndex = 0;
    nodes = [];
    if (!rootOverride) {
        getSlotMeta(slots).alive = true;
    }
    const visitedFibers = new Set();
    const traverse = (e, pathKey) => {
        if (e == null || typeof e === 'boolean') return e;
        if (Array.isArray(e)) return traverseChildren(e, pathKey);
        if (!react.isValidElement(e)) return e;
        if (typeof e.type === 'function') {
            const typeName = e.type.name || 'anon';
            const key = `${pathKey}#${typeName}`;
            visitedFibers.add(key);
            const prevSlots = activeSlots;
            const prevIndex = hookIndex;
            let compSlots = fiberSlots.get(key);
            if (!compSlots) {
                compSlots = [];
                fiberSlots.set(key, compSlots);
            }
            getSlotMeta(compSlots).alive = true;
            activeSlots = compSlots;
            hookIndex = 0;
            let rendered;
            try {
                rendered = e.type(e.props);
            } finally {
                activeSlots = prevSlots;
                hookIndex = prevIndex;
            }
            return traverse(rendered, key);
        }
        nodes.push(e);
        return react.cloneElement(e, {}, traverseChildren(e.props.children, `${pathKey}/${String(e.type)}`));
    };
    const traverseChildren = (children, basePath) => {
        const counts = new Map();
        return react.Children.map(children, (child) => {
            if (child == null || typeof child === 'boolean') return child;
            const isFnOrHost = typeof child.type === 'function' || typeof child.type === 'string';
            const identity = child.key != null ? 'k:' + child.key : (isFnOrHost ? child.type : String(child.type));
            const n = counts.get(identity) ?? 0;
            counts.set(identity, n + 1);
            const tag = typeof child.type === 'string' ? child.type : (child.type && child.type.name) || 'frag';
            return traverse(child, `${basePath}/${tag}${child.key != null ? '[' + child.key + ']' : ''}.${n}`);
        });
    };
    html = ssr(traverse(rootOverride ? rootOverride() : out.default(), 'root'));
    for (const [key, compSlots] of [...fiberSlots]) {
        if (!visitedFibers.has(key)) {
            cleanupFiberSlots(compSlots);
            fiberSlots.delete(key);
        }
    }
    effects.splice(0).forEach(fn => fn());
}
function button(label) {
    const match = nodes.find(e => e.type === 'button' && [].concat(e.props.children).join('').includes(label));
    assert.ok(match, 'Missing button ' + label);
    return match.props;
}
const box = id => nodes.find(e => e.type === 'input' && e.props.type === 'checkbox' && e.props['aria-label'] === id)?.props;
const dialog = () => nodes.find(e => e.type === 'dialog');
const buttons = label => nodes.filter(e => e.type === 'button' && [].concat(e.props.children).join('').includes(label));
const buttonExact = text => {
    const match = nodes.find(e => e.type === 'button' && [].concat(e.props.children).join('') === text);
    assert.ok(match, 'Missing exact button ' + text);
    return match.props;
};
const byAria = (label, tag = 'button') => {
    const match = nodes.find(e => e.type === tag && e.props['aria-label'] === label);
    assert.ok(match, 'Missing aria element ' + label);
    return match.props;
};
async function tick() {
    await new Promise(resolve => setImmediate(resolve));
    render();
}
async function scan() {
    await button('深度诊断').onClick();
    await tick();
}
function toggle(id) {
    box(id).onChange();
    render();
}
function navigate(label) {
    const tab = nodes.find(e => e.type === 'button' && e.props.className?.startsWith('nav-item') &&
        [].concat(e.props.children).includes(label));
    assert.ok(tab, 'Missing tab ' + label);
    tab.props.onClick();
    render();
}
async function setQueue(items, codexRunning = true) {
    queue = { queue: { items, targetProvider: 'openai' }, codex_running: codexRunning, executing: false };
    events['auto-repair-changed']();
    await tick();
}
const callArgs = cmd => calls.filter(x => x.cmd === cmd).map(x => x.args);
const enqueued = () => callArgs('enqueue_unified_repairs');
const task = (id, extra = {}) => ({ threadId: id, staleRoots: [], lineageBreaks: [], oversizedImages: 0, ...extra });
const conflict = { providerMismatch: 'custom' };
const allowed = { ...conflict, canMigrate: true };
test('独立修复解耦、单一选择模型、导出筛选、队列、预检和历史', async (context) => {
    render();
    await tick();
    const navLabels = nodes
        .filter(e => e.type === 'button' && e.props.className?.startsWith('nav-item'))
        .map(e => [].concat(e.props.children).join(''));
    assert.deepEqual(navLabels, ['用量', '任务', '记录']);
    navigate('任务');
    tasks = [
        task('same', { modelMismatch: 'old' }),
        task('migrate', allowed),
        task('mixed', { ...allowed, staleRoots: [{}] }),
        task('legacy', conflict),
        task('blocked', { ...conflict, canMigrate: false, modelMismatch: 'old' }),
        task('roots', { ...conflict, staleRoots: [{}] }),
        task('images', { ...conflict, oversizedImages: 2 }),
        task('flag', { canMigrate: true }),
    ];
    await scan();
    // 纯提供商差异与纯超大图片任务不可被「修复所选」自动选中；
    // 跨提供商但带独立修复项（mixed/roots）与同提供商模型不匹配（same）默认勾选。
    for (const id of ['migrate', 'legacy', 'blocked', 'flag', 'images']) {
        assert.equal(box(id).disabled, true);
        assert.equal(box(id).checked, false);
    }
    for (const id of ['same', 'mixed', 'roots']) {
        assert.equal(box(id).disabled, false);
        assert.equal(box(id).checked, true);
    }
    assert.match(html, /可独立修复 3/);
    assert.match(html, /已选 3 \/ 3/);
    assert.doesNotMatch(html, /有待修复\/冲突项/);
    assert.match(html, /3 个待修复项/);
    let release;
    hold = new Promise(r => { release = r; });
    const click = button('排队修复所选 (3)').onClick, one = click();
    await click();
    assert.equal(enqueued().length, 1);
    assert.deepEqual(enqueued(), [{ threadIds: ['same', 'mixed', 'roots'] }]);
    release();
    await one;
    hold = null;
    await tick();
    assert.equal(dialog(), undefined);
    assert.equal(callArgs('execute_auto_repair_now').length, 0);
    context.diagnostic('repair IPC sends threadIds only and excludes pure oversized image tasks');

    // 单选/全选/筛选变化与提交计数严格一致，且导出报告携带 statusFilter；
    // 「图片瘦身预览」仅单任务可选，统一进入逐图预览窗，不调用旧 enqueue_image_slim。
    inventoryTasks = [
        {
            threadId: 'inv-healthy',
            title: '健康任务',
            project: 'demo',
            modelProvider: 'openai',
            model: 'selected-model',
            shardFormat: '.jsonl',
            totalBytes: 1024,
            updatedAt: 1700000000,
            archived: false,
            hasComplexCheckpoint: false,
            isParentOfOthers: false,
            providerMismatch: null,
            modelMismatch: null,
            staleRootsCount: 0,
            lineageBreaksCount: 0,
            oversizedImages: 2,
            canMigrate: false,
        },
        {
            threadId: 'inv-complex',
            title: '复杂任务',
            project: 'demo',
            modelProvider: 'custom',
            model: 'other',
            shardFormat: '.jsonl',
            totalBytes: 2048,
            updatedAt: 1700000000,
            archived: false,
            hasComplexCheckpoint: true,
            isParentOfOthers: false,
            providerMismatch: 'custom',
            modelMismatch: null,
            staleRootsCount: 0,
            lineageBreaksCount: 0,
            oversizedImages: 0,
            canMigrate: false,
        },
    ];
    tasks = [task('same', { modelMismatch: 'old' })];
    await button('刷新列表').onClick();
    await tick();
    await scan();
    assert.equal(box('same').checked, true);
    assert.match(html, /已选 1 \/ 3/);
    assert.match(html, /可独立修复 1/);
    toggle('全选');
    assert.match(html, /已选 3 \/ 3/);
    const statusSelect = () => nodes.find(e => e.type === 'select' && e.props['aria-label'] === '状态筛选').props;
    statusSelect().onChange({ target: { value: 'healthy' } });
    render();
    await tick();
    assert.match(html, /已选 1 \/ 1/);
    assert.equal(button('更改提供商 (1)').disabled, false);
    assert.equal(buttonExact('图片瘦身预览').disabled, false);
    assert.equal(button('修复所选').disabled, true);
    buttonExact('图片瘦身预览').onClick();
    await tick();
    assert.ok(dialog());
    assert.match(html, /选择图片瘦身/);
    assert.doesNotMatch(html, /确认历史图片瘦身/);
    assert.deepEqual(callArgs('list_thread_images').at(-1).threadId, 'inv-healthy');
    dialog().props.onCancel();
    render();
    assert.equal(callArgs('enqueue_image_slim').length, 0);
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);
    byAria('全选', 'input').onChange();
    render();
    await button('导出 JSON').onClick();
    await tick();
    assert.equal(callArgs('export_tasks_report').at(-1).filter.status, 'healthy');
    statusSelect().onChange({ target: { value: 'has_images' } });
    render();
    await tick();
    assert.match(html, /全选 \(1\)/);
    await button('导出 JSON').onClick();
    await tick();
    assert.equal(callArgs('export_tasks_report').at(-1).filter.status, 'has_images');
    statusSelect().onChange({ target: { value: 'complex' } });
    render();
    await tick();
    assert.match(html, /全选 \(1\)/);
    await button('导出 JSON').onClick();
    await tick();
    assert.equal(callArgs('export_tasks_report').at(-1).filter.status, 'complex');
    statusSelect().onChange({ target: { value: 'all' } });
    render();
    await tick();
    await button('导出 JSON').onClick();
    await tick();
    assert.equal(callArgs('export_tasks_report').at(-1).filter.status, null);
    inventoryTasks = [];
    await button('刷新列表').onClick();
    await tick();
    context.diagnostic('single selection model prunes hidden items across filters and export sends statusFilter');

    // 空入队结果保护检查
    tasks = [task('empty-test', { modelMismatch: 'old' })];
    await scan();
    nextEnqueueCount = 0;
    await button('排队修复所选 (1)').onClick();
    await tick();
    assert.match(html, /没有任务入队/);
    assert.equal(box('empty-test').checked, true);
    assert.equal(callArgs('execute_auto_repair_now').length, 0);
    context.diagnostic('empty enqueue keeps selection and surfaces error');

    await setQueue([{ threadId: 'queued', status: 'pending', migrationFrom: 'custom' }]);
    assert.match(html, /含 1 个提供商迁移/);
    assert.match(html, /更改提供商：custom → openai/);
    assert.equal(button('执行队列').disabled, true);
    await button('取消').onClick();
    await tick();
    assert.deepEqual(callArgs('cancel_auto_repair_item').at(-1), { threadId: 'queued' });
    events['auto-repair-progress']({ payload: { elapsedMs: 61, settled: 1, total: 1, threadId: 'queued', ok: true } });
    render();
    assert.match(html, /本项耗时 61 ms/);
    await setQueue([]);
    context.diagnostic('queue source and target, waiting state, cancellation, timing');
    const input = () => nodes.find(e => e.type === 'input' && e.props.placeholder?.includes('codex://threads/')).props;
    assert.equal(button('迁移预检').disabled, true);
    input().onChange({ target: { value: '  synthetic-id  ' } });
    render();
    const pending = button('迁移预检').onClick();
    render();
    assert.equal(button('预检中').disabled, true);
    assert.deepEqual(callArgs('preview_migration'), [{ input: 'synthetic-id' }]);
    resolvePreview({ currentProvider: 'custom', targetProvider: 'openai', currentModel: 'old', targetModel: 'new', providerConflict: true, cwdMissing: null, staleRoots: 0, replay: null, replayError: '上下文缺失' });
    await pending;
    await tick();
    assert.match(html, /仅在本地只读检查/);
    assert.match(html, /无法完整检查会话上下文/);
    assert.equal(html.match(/<dialog[\s\S]*?<\/dialog>/)[0].match(/<button/g).length, 1);
    assert.equal(enqueued().length, 2);
    button('关闭').onClick();
    render();
    context.diagnostic('preview remains read-only');
    navigate('记录');
    await flushTimers(20);
    assert.match(html, /status-ok">本地迁移完成/);
    assert.match(html, /真实请求需在 Codex 中继续对话验证/);
    assert.match(html, /耗时 0 ms/);
    assert.match(html, /耗时 57 ms/);
    nodes.find(e => e.type === 'input').props.onChange({ target: { value: '提供商迁移' } });
    render();
    assert.match(html, /migrated/);
    assert.match(html, /已跳过/);
    assert.doesNotMatch(html, /model repaired/);
    context.diagnostic('searchable migration records, local completion wording and elapsed time');
});

test('配置转换保留非默认 web_search_note_max、全局阈值与退役 key 且导出不含密钥', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const baseCfg = {
        listen: '127.0.0.1:8788',
        log_level: 'info',
        log_file: '',
        entries: {
            kimi1: {
                display_name: 'Kimi 1',
                enabled: true,
                preset: 'kimi',
                upstream: 'https://api.kimi.com/coding/v1',
                models: [],
                compat: {
                    web_search: 'note',
                    web_search_note_max: 7,
                },
            },
        },
        retired_entry_keys: ['old-entry'],
        orphan_header: true,
        image_slim_threshold_mb: 32,
        image_slim_keep_recent: 3,
    };
    const rows = types.toEntryRows(baseCfg);
    assert.equal(rows.length, 1);
    assert.equal(rows[0].web_search_note_max, '7');
    rows[0].models = [{ id: 'kimi-k3', display_name: 'kimi-k3（Kimi 1）', context_window: 1000000 }];
    const saved = types.toConfig(rows, baseCfg);
    assert.equal(saved.entries.kimi1.compat.web_search_note_max, 7);
    assert.deepEqual(saved.retired_entry_keys, ['old-entry']);
    assert.equal(saved.image_slim_threshold_mb, 32);
    assert.equal(saved.image_slim_keep_recent, 3);
    assert.equal(types.emptyConfig.image_slim_threshold_mb, 15);
    assert.equal('api_key' in saved.entries.kimi1, false);
    assert.equal('aliases' in saved.entries.kimi1, false);
    assert.equal('routes' in saved, false);
    const exported = types.exportRoutesPayload(rows);
    assert.doesNotMatch(exported, /api_key/i);
    assert.match(exported, /"web_search_note_max": 7/);
});

test('预设推断与模型勾选合并保留既有元数据', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    assert.equal(types.inferEffectivePreset('', 'https://api.deepseek.com'), 'deepseek');
    assert.equal(types.inferEffectivePreset('', 'https://api.kimi.com/coding/v1'), 'kimi');
    assert.equal(types.inferEffectivePreset('', 'https://api.moonshot.cn/v1'), 'kimi');
    assert.equal(types.inferEffectivePreset('', 'https://open.bigmodel.cn/api/v1'), 'glm');
    assert.equal(types.inferEffectivePreset('', 'https://relay.example.invalid/v1'), 'generic');
    assert.equal(types.inferEffectivePreset('kimi', 'https://relay.example.invalid/v1'), 'kimi');

    const merged = types.mergeSelectedModels(
        [
            { id: 'kimi-k3', display_name: 'K3 主力', context_window: 262144 },
            { id: 'old-model', display_name: '旧模型', context_window: 128000 },
        ],
        ['kimi-k3', 'k3.1-pro', 'kimi-k3'],
    );
    assert.deepEqual(merged, [
        { id: 'kimi-k3', display_name: 'K3 主力', context_window: 262144 },
        { id: 'k3.1-pro', display_name: null, context_window: null },
    ]);
});

test('toEntryRows 与 toConfig 严格保留 entry_order 并去重容错', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const cfg = {
        listen: '127.0.0.1:8788',
        log_level: 'info',
        log_file: '',
        entries: {
            alpha: { display_name: 'A', enabled: true, upstream: 'https://a.example.invalid', models: [], compat: {} },
            beta: { display_name: 'B', enabled: true, upstream: 'https://b.example.invalid', models: [], compat: {} },
            gamma: { display_name: 'G', enabled: true, upstream: 'https://g.example.invalid', models: [], compat: {} },
        },
        entry_order: ['gamma', 'missing', 'alpha', 'gamma'],
        orphan_header: true,
    };
    const rows = types.toEntryRows(cfg);
    assert.deepEqual(rows.map((r) => r.key), ['gamma', 'alpha', 'beta']);
    const reordered = [rows[2], rows[0], rows[1]];
    const saved = types.toConfig(reordered, cfg);
    assert.deepEqual(saved.entry_order, ['beta', 'gamma', 'alpha']);
    const exported = JSON.parse(types.exportRoutesPayload(reordered));
    assert.deepEqual(exported.entry_order, ['beta', 'gamma', 'alpha']);
});

test('更改提供商弹窗按提供商分组并显示用户命名（不含 hcy- 前缀）', () => {
    const modalPath = path.resolve(path.join(__dirname, 'components/ChangeProviderModal.tsx'));
    const states = ['halcyon', {
        targetProvider: 'halcyon',
        defaultModel: 'hcy-k1/m1',
        candidateModels: ['hcy-k1/m1', 'hcy-k1/m2', 'hcy-z1/g1'],
        candidateModelOptions: [
            { id: 'hcy-k1/m1', displayName: '主力模型', group: 'Kimi 主力', realModel: 'm1' },
            { id: 'hcy-k1/m2', displayName: 'm2', group: 'Kimi 主力', realModel: 'm2' },
            { id: 'hcy-z1/g1', displayName: 'g1', group: 'z1', realModel: 'g1' },
        ],
        missingKeyWarning: null,
        sourceNote: '',
    }, 'hcy-k1/m1', false, false, null];
    let idx = 0;
    const restoreReact = patchReactHooks({
        useState: (init) => [idx < states.length ? states[idx++] : (typeof init === 'function' ? init() : init), () => {}],
        useRef: (init) => ({ current: init }),
        useEffect: () => {},
    });
    moduleCache.delete(modalPath);
    try {
        const modal = loadTsModule(modalPath);
        const rendered = ssr(modal.default({
            tasks: [{ threadId: 't1', modelProvider: 'halcyon' }],
            registeredProviders: [{ id: 'halcyon', name: 'Codex Switch', isActive: true }],
            defaultProvider: 'halcyon',
            codexRunning: false,
            onClose: () => {},
            onSuccess: () => {},
        }));
        assert.match(rendered, /更改提供商（1 个任务）/);
        assert.match(rendered, /<optgroup label="Kimi 主力">/);
        assert.match(rendered, /<optgroup label="z1">/);
        assert.match(rendered, /<option value="hcy-k1\/m1"[^>]*>主力模型<\/option>/);
        assert.match(rendered, /<option value="hcy-k1\/m2"[^>]*>m2<\/option>/);
        assert.match(rendered, /<option value="hcy-z1\/g1"[^>]*>g1<\/option>/);
        assert.doesNotMatch(rendered, /<option[^>]*>hcy-/);
        assert.match(rendered, /也支持在同一提供商下切换模型/);
    } finally {
        restoreReact();
        moduleCache.delete(modalPath);
    }
});

test('修复与更改结果弹窗展示完整原因、默认筛选失败并支持切换与关闭', () => {
    const modalPath = path.resolve(path.join(__dirname, 'components/RepairResultModal.tsx'));
    let restoreReact = null;
    const renderModal = (summary, overrideFilter, handlers = {}) => {
        const captured = { buttons: [] };
        let usedFilter = null;
        let stateIdx = 0;
        if (restoreReact) restoreReact();
        restoreReact = patchReactHooks({
            useState: (init) => {
                const val = typeof init === 'function' ? init() : init;
                if (stateIdx === 0) {
                    usedFilter = overrideFilter ?? val;
                    stateIdx++;
                    return [usedFilter, () => {}];
                }
                stateIdx++;
                return [val, () => {}];
            },
            useRef: (init) => ({ current: init }),
            useEffect: () => {},
        });
        moduleCache.delete(modalPath);
        const modal = loadTsModule(modalPath);
        const tree = modal.default({
            summary,
            onClose: handlers.onClose ?? (() => {}),
            onOpenLog: handlers.onOpenLog ?? (() => {}),
        });
        const collectButtons = (el) => {
            if (!el || typeof el !== 'object') return;
            if (Array.isArray(el)) { el.forEach(collectButtons); return; }
            if (el.type === 'button') captured.buttons.push(el);
            collectButtons(el.props?.children);
        };
        collectButtons(tree);
        return { html: ssr(tree), buttons: captured.buttons, usedFilter };
    };
    try {
        let closed = 0;
        let openedLog = 0;
        const mixed = {
            done: 1,
            failed: 1,
            skipped: 3,
            remaining: 2,
            elapsedMs: 5400,
            paused: true,
            items: [
                { threadId: 't-ok', title: '任务A', project: 'demo', outcome: 'done', details: ['模型：已切换'] },
                { threadId: 't-err', title: '任务B', project: 'demo', outcome: 'failed', details: ['错误：目标不兼容'] },
                { threadId: 't-s1', title: '任务C', project: null, outcome: 'skipped', phase: 'enqueue', details: ['原因一'] },
                { threadId: 't-s2', title: '任务D', project: null, outcome: 'skipped', phase: 'enqueue', details: ['原因二'] },
                { threadId: 't-s3', title: '任务E', project: null, outcome: 'skipped', details: ['原因三'] },
            ],
        };
        const r1 = renderModal(mixed, undefined, {
            onClose: () => { closed++; },
            onOpenLog: () => { openedLog++; },
        });
        assert.equal(r1.usedFilter, 'failed');
        assert.match(r1.html, /成功 1/);
        assert.match(r1.html, /失败 1/);
        assert.match(r1.html, /跳过 3/);
        assert.match(r1.html, /待执行 2/);
        assert.match(r1.html, /5\.4s/);
        assert.match(r1.html, /剩余 2 项待执行/);
        assert.match(r1.html, /错误：目标不兼容/);
        assert.doesNotMatch(r1.html, /任务A/);

        const logBtn = r1.buttons.find((b) => [].concat(b.props.children).join('').includes('查看修复记录'));
        assert.ok(logBtn);
        logBtn.props.onClick();
        assert.equal(openedLog, 1);
        assert.equal(closed, 1);

        const skipOnly = {
            title: '未能入队',
            done: 0,
            failed: 0,
            skipped: 4,
            remaining: 0,
            elapsedMs: 0,
            paused: false,
            items: [
                { threadId: 's1', title: '跳过1', project: null, outcome: 'skipped', phase: 'enqueue', details: ['完整原因一'] },
                { threadId: 's2', title: '跳过2', project: null, outcome: 'skipped', phase: 'enqueue', details: ['完整原因二'] },
                { threadId: 's3', title: '跳过3', project: null, outcome: 'skipped', phase: 'enqueue', details: ['完整原因三'] },
                { threadId: 's4', title: '跳过4', project: null, outcome: 'skipped', phase: 'enqueue', details: ['完整原因四'] },
            ],
        };
        const r2 = renderModal(skipOnly);
        assert.equal(r2.usedFilter, 'all');
        assert.match(r2.html, /未能入队/);
        assert.match(r2.html, /入队跳过/);
        for (const reason of ['完整原因一', '完整原因二', '完整原因三', '完整原因四']) {
            assert.match(r2.html, new RegExp(reason));
        }
    } finally {
        if (restoreReact) restoreReact();
        restoreReact = null;
        moduleCache.delete(modalPath);
    }
});

test('内嵌设置展示 4 项分类标签与更新红点（无弹窗遮罩/关闭X）', async () => {
    resetAppHarness();
    appInfoMock = async () => ({
        version: '1.1.0', product: 'Codex Switch', repository: 'weyham/cx-switch',
        update_source: 'cdn', update_status: '有更新', update_note: '', available_version: '1.2.0',
    });
    render();
    await tick();
    await tick();
    try {
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();
        const aside = nodes.find(e => e.type === 'aside' && e.props.className === 'side');
        const sideHtml = ssr(aside);
        const labels = [...sideHtml.matchAll(/class="settings-nav-item[^"]*"[^>]*><span>([^<]+)<\/span>/g)].map(m => m[1]);
        assert.deepEqual(labels, ['全局与接入', '上游入口', '兼容自检', '关于与更新']);
        assert.match(sideHtml, /nav-dot/);
        assert.doesNotMatch(html, /settings-modal-close/);
        settingsCatBtn('关于与更新').onClick();
        render();
        assert.match(html, /<h3>关于与更新<\/h3>/);
        assert.equal(nodes.some(e => e.type === 'dialog'), false);
    } finally {
        resetAppHarness();
    }
});

test('拉取模型只给新模型补元数据，不覆盖已有模型配置', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const existing = {
        id: 'kimi-k3',
        display_name: '用户自定义名',
        context_window: 262144,
        supported_reasoning_levels: ['high'],
        default_reasoning_level: 'high',
    };
    const merged = types.mergeSelectedModels(
        [existing],
        ['kimi-k3', 'glm-5.3'],
        [{
            id: 'glm-5.3',
            contextWindow: 1048576,
            supportedReasoningLevels: ['low', 'high', 'max'],
            defaultReasoningLevel: 'high',
            inputModalities: ['text', 'image'],
        }],
    );
    assert.deepEqual(merged[0], existing);
    assert.deepEqual(merged[1], {
        id: 'glm-5.3',
        display_name: null,
        context_window: 1048576,
        supported_reasoning_levels: ['low', 'high', 'max'],
        default_reasoning_level: 'high',
        input_modalities: ['text', 'image'],
    });
});

test('推理档位按固定顺序规范化，默认档位只在支持集合内回退', () => {
    const reasoning = loadTsModule(path.join(__dirname, 'reasoning.ts'));
    assert.deepEqual(reasoning.canonicalReasoningLevels([' high ', 'max', 'bogus', 'low', 'max']), ['low', 'high', 'max']);
    assert.deepEqual(reasoning.canonicalReasoningLevels(['none']), ['none']);
    assert.equal(reasoning.canonicalReasoningLevels(['bogus']), null);
    assert.deepEqual(reasoning.unknownReasoningLevels(['high', 'bogus', 'bogus']), ['bogus']);
    assert.equal(reasoning.fallbackReasoningLevel(['low', 'high', 'max'], 'low'), 'low');
    assert.equal(reasoning.fallbackReasoningLevel(['low', 'max'], 'xhigh'), 'max');
    assert.equal(reasoning.fallbackReasoningLevel(['low', 'medium'], 'medium'), 'medium');
    assert.equal(reasoning.fallbackReasoningLevel(['none'], 'high'), 'none');
    assert.equal(reasoning.fallbackReasoningLevel([], 'high'), null);
});

test('项目全选框位于项目名前，项目组有层级缩进和待修复计数', () => {
    const groups = loadTsModule(path.join(__dirname, 'components/ProjectGroups.tsx'));
    const rows = [{ threadId: 'task-a', title: '任务A' }, { threadId: 'task-b', title: '任务B' }];
    const html = ssr(groups.default({
        name: 'demo',
        rows,
        getRowId: (row) => row.threadId,
        selectedIds: new Set(['task-a']),
        checkableIds: new Set(['task-a', 'task-b']),
        onToggleGroup: () => {},
        collapsed: false,
        onToggleCollapsed: () => {},
        issueCount: 1,
        renderRow: (row) => react.createElement('div', null, row.title),
    }));
    assert.match(html, /全选项目 demo/);
    const headSlice = html.slice(html.indexOf('project-group-head'), html.indexOf('project-group-rows'));
    assert.ok(headSlice.indexOf('type="checkbox"') < headSlice.indexOf('<svg') && headSlice.indexOf('tc-check-slot') > 0);
    assert.match(html, /project-group-rows/);
    assert.match(html, /2 个任务 · 1 个待修复项/);
    assert.ok(html.indexOf('type="checkbox"') < html.indexOf('<strong>demo</strong>'));
    const unassigned = ssr(groups.default({
        name: groups.UNASSIGNED_PROJECT,
        rows: [],
        getRowId: (row) => row.threadId,
        collapsed: true,
        onToggleCollapsed: () => {},
        showCheckboxes: false,
        renderRow: (row) => react.createElement('div', null, row.title),
    }));
    assert.match(unassigned, /project-unassigned/);
});

test('修复记录按项目分组，继承项目带父任务标识，未归属项目置底', () => {
    const page = loadTsModule(path.join(__dirname, 'pages/RepairLogPage.tsx'));
    const records = [
        { threadId: 'task-a', title: '任务A', project: 'demo', projectSource: 'parent', kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-01 00:00:00' },
        { threadId: 'task-b', title: '任务B', project: null, projectSource: null, kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-01 00:00:00' },
    ];
    const html = ssr(page.default({ records, query: '', setQuery: () => {}, onDelete: () => {}, onClear: () => {} }));
    assert.match(html, /项目 demo/);
    assert.match(html, /继承自父任务/);
    assert.match(html, /未归属项目/);
    assert.ok(html.indexOf('项目 demo') < html.indexOf('未归属项目'));
});

test('失效工作目录修复是独立门类，弹窗不更改模型或提供商', () => {
    const modal = loadTsModule(path.join(__dirname, 'components/CwdRepairDialog.tsx'));
    const html = ssr(modal.default({
        tasks: [{ threadId: 'bad-cwd', title: '系统问题', project: null, cwdExists: false }],
        codexRunning: true,
        onClose: () => {},
        onSuccess: () => {},
    }));
    assert.match(html, /修复工作目录/);
    assert.match(html, /只用于工作目录已失效的任务/);
    assert.match(html, /不会更改模型或提供商/);
    assert.match(html, /目录必须已经存在/);
    assert.match(html, /确认并排队修复/);
});

test('子代理单独更改提供商需风险确认且不自动放行', async () => {
    const modal = loadTsModule(path.join(__dirname, 'components/ChangeProviderModal.tsx')).default;
    resetAppHarness();
    const providers = [{ id: 'openai', name: 'OpenAI', isActive: true }];
    const subOnly = [{ threadId: 'sub-a', source: 'subagent', modelProvider: 'custom' }];
    await renderElement(() => react.createElement(modal, {
        tasks: subOnly, registeredProviders: providers, defaultProvider: 'openai', codexRunning: true,
        onClose: () => {}, onSuccess: () => {},
    }));
    assert.match(html, /子代理任务/);
    assert.match(html, /保持待副本验收，验收通过前不会执行/);
    assert.doesNotMatch(html, /验收通过前队列不会写入原任务/);
    assert.equal(button('单独确认子代理更改').disabled, true);
    await button('单独确认子代理更改').onClick();
    assert.equal(callArgs('enqueue_provider_change').length, 0);
    byAria('单独确认子代理风险', 'input').onChange({ target: { checked: true } });
    render();
    assert.equal(button('单独确认子代理更改').disabled, false);
    await button('单独确认子代理更改').onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_provider_change'), [{ threadIds: ['sub-a'], targetProvider: 'openai', targetModel: 'selected-model' }]);
    assert.equal(callArgs('approve_subagent_migration').length, 0);

    resetAppHarness();
    await renderElement(() => react.createElement(modal, {
        tasks: [...Array.from({ length: 6 }, (_, i) => ({ threadId: 'sub-' + i, source: 'subagent' })),
            { threadId: 'normal-1', source: 'normal' }, { threadId: 'normal-2', source: 'normal' }],
        registeredProviders: providers, defaultProvider: 'openai', codexRunning: true,
        onClose: () => {}, onSuccess: () => {},
    }));
    assert.doesNotMatch(html, /请先分开选择|不能同批更改提供商/);
    assert.match(html, /第 1 批：普通任务 2 个/);
    assert.match(html, /第 2 批：子代理 \/ fork 6 个/);
    assert.match(html, /不会向后端发送普通\+子代理混批/);
    assert.match(html, /我了解风险，同意普通批成功入队后继续提交子代理批；子代理批仍需副本验收/);
    const mixedBtn = button('按顺序入队');
    assert.equal([mixedBtn.children].flat().join(''), '按顺序入队（普通 2 → 子代理 6）');
    assert.equal(mixedBtn.disabled, true);
    await mixedBtn.onClick();
    assert.equal(callArgs('enqueue_provider_change').length, 0);
});

test('D2 正常项目任务无入口且不可入队，纯失效目录任务经独立弹窗修复', async () => {
    const directModal = loadTsModule(path.join(__dirname, 'components/CwdRepairDialog.tsx')).default;
    resetAppHarness();
    await renderElement(() => react.createElement(directModal, {
        tasks: [{ threadId: 'ok-cwd', title: '正常任务', project: 'demo', projectSource: 'assignment', cwdExists: true, archived: false, source: 'normal' }],
        codexRunning: false,
        onClose: () => {},
        onSuccess: () => {},
    }));
    assert.match(html, /包含非工作目录失效的任务/);
    const badSubmit = button('确认修复');
    assert.equal(badSubmit.disabled, true);
    await badSubmit.onClick();
    assert.equal(callArgs('enqueue_cwd_repair').length, 0);

    resetAppHarness();
    inventoryTasks = [
        { threadId: 'normal-task', title: '正常项目任务', project: 'demo', projectSource: 'assignment', cwdExists: true, archived: false, source: 'normal' },
        { threadId: 'bad-cwd', title: '失效目录任务', project: null, projectSource: null, cwdExists: false, archived: false, source: 'normal' },
    ];
    render();
    await tick();
    navigate('任务');
    await tick();
    assert.match(html, /项目 demo/);
    assert.match(html, /未归属项目/);
    toggle('正常项目任务');
    assert.equal(buttons('修复工作目录').length, 0, '正常任务选中时绝不显示工作目录修复入口');
    toggle('失效目录任务');
    const mixedCwd = button('修复工作目录 (1)');
    assert.equal(mixedCwd.disabled, true);
    await mixedCwd.onClick();
    render();
    assert.equal(dialog(), undefined);
    assert.equal(callArgs('enqueue_cwd_repair').length, 0);
    toggle('正常项目任务');
    assert.equal(button('修复工作目录 (1)').disabled, false);
    await button('修复工作目录 (1)').onClick();
    render();
    assert.ok(dialog());
    assert.match(html, /只用于工作目录已失效的任务/);
    await button('选择目录').onClick();
    await tick();
    await button('确认并排队修复').onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_cwd_repair'), [{ threadIds: ['bad-cwd'], targetCwd: 'C:\\Work' }]);
});

test('项目按最近活动排序、未归属置底、父继承标识与项目全选位置正确', async () => {
    const pg = loadTsModule(path.join(__dirname, 'projectGrouping.ts'));
    const sorted = pg.groupByProject(
        [
            { name: 'a-old', project: 'Alpha', activity: 100 },
            { name: 'b-new', project: 'Beta', activity: 300 },
            { name: 'orphan', project: null, activity: 999 },
            { name: 'a-new', project: 'Alpha', activity: 200 },
        ],
        (item) => item.project,
        (item) => item.activity,
    );
    assert.deepEqual(sorted.map((g) => g.name), ['Beta', 'Alpha', pg.UNASSIGNED_PROJECT]);
    assert.deepEqual(sorted[1].rows.map((r) => r.name), ['a-new', 'a-old']);

    resetAppHarness();
    inventoryTasks = [
        { threadId: 'a-old', title: 'Alpha旧任务', project: 'Alpha', projectSource: 'assignment', updatedAt: 100, cwdExists: true, source: 'normal' },
        { threadId: 'a-sub', title: 'Alpha子任务', project: 'Alpha', projectSource: 'parent', parentThreadId: 'a-old', updatedAt: 200, cwdExists: true, source: 'subagent' },
        { threadId: 'b-new', title: 'Beta新任务', project: 'Beta', projectSource: 'state_db', updatedAt: 300, cwdExists: true, source: 'normal' },
        { threadId: 'orphan', title: '未归属任务', project: null, projectSource: null, cwd: 'F:\\cwd-not-project', updatedAt: 999, cwdExists: true, source: 'subagent', parentThreadId: null },
    ];
    render();
    await tick();
    navigate('任务');
    await tick();
    const posBeta = html.indexOf('aria-label="项目 Beta"');
    const posAlpha = html.indexOf('aria-label="项目 Alpha"');
    const posUnassigned = html.indexOf('aria-label="项目 未归属项目"');
    assert.ok(posBeta > 0 && posBeta < posAlpha && posAlpha < posUnassigned, '项目应按最近活动排序，未归属项目置底');
    assert.doesNotMatch(html, /aria-label="项目 cwd-not-project"/);
    assert.match(html, /继承自父任务/);

    byAria('全选项目 Alpha', 'input').onChange();
    render();
    assert.equal(box('Alpha旧任务').checked, true);
    assert.equal(box('Alpha子任务').checked, true);
    assert.equal(box('Beta新任务').checked, false);
    byAria('收起项目 Alpha', 'button').onClick();
    render();
    assert.doesNotMatch(html, /Alpha旧任务/);
    byAria('展开项目 Alpha', 'button').onClick();
    render();
    assert.match(html, /Alpha旧任务/);
});

test('修复记录按当前有效归属展示且保留原始删除下标，不改历史对象', async () => {
    const page = loadTsModule(path.join(__dirname, 'pages/RepairLogPage.tsx')).default;
    resetAppHarness();
    inventoryTasks = [
        { threadId: 't1', project: '现项目', projectSource: 'assignment' },
        { threadId: 't2', project: null, projectSource: null },
        { threadId: 't3', project: '继承项目', projectSource: 'parent' },
    ];
    const records = [
        { threadId: 't1', title: '记录一', project: '旧项目', projectSource: 'assignment', kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-01 10:00:00' },
        { threadId: 't2', title: '记录二', project: '旧项目', projectSource: 'assignment', kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-02 10:00:00' },
        { threadId: 't3', title: '记录三', project: null, projectSource: null, kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-03 10:00:00' },
    ];
    const deleted = [];
    await renderElement(() => react.createElement(page, {
        records, query: '', setQuery: () => {}, onDelete: (i) => deleted.push(i), onClear: () => {},
    }));
    await tick();
    const posInherited = html.indexOf('aria-label="项目 继承项目"');
    const posCurrent = html.indexOf('aria-label="项目 现项目"');
    const posUnassigned = html.indexOf('aria-label="项目 未归属项目"');
    assert.ok(posInherited > 0 && posCurrent > posInherited && posUnassigned > posCurrent, '历史记录应按最近执行时间排组且未归属置底');
    assert.doesNotMatch(html, /aria-label="项目 旧项目"/);
    assert.match(html, /继承自父任务/);
    assert.equal(records[0].project, '旧项目', '不得原地修改历史对象');
    const recordCards = nodes.filter(e => e.type === 'div' && e.props.className === 'repair-task-name');
    assert.equal(recordCards.length, 3);
    const deleteButtons = nodes.filter(e => e.type === 'button' && e.props.title === '删除这条记录');
    deleteButtons[0].props.onClick();
    assert.deepEqual(deleted, [2]);

    await renderElement(() => react.createElement(page, {
        records, query: '记录二', setQuery: () => {}, onDelete: (i) => deleted.push(i), onClear: () => {},
    }));
    await tick();
    const filteredDelete = nodes.filter(e => e.type === 'button' && e.props.title === '删除这条记录');
    assert.equal(filteredDelete.length, 1);
    filteredDelete[0].props.onClick();
    assert.deepEqual(deleted, [2, 1]);
});

test('推理档位完整顺序、自动默认档位显示与单模型编辑保存（无批量）', async () => {
    const reasoning = loadTsModule(path.join(__dirname, 'reasoning.ts'));
    assert.deepEqual(reasoning.REASONING_LEVELS, ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra']);
    assert.deepEqual(reasoning.canonicalReasoningLevels(['ULTRA', 'high', 'NONE', 'ultra']), ['none', 'high', 'ultra']);
    assert.equal(reasoning.fallbackReasoningLevel(['low', 'medium'], null), 'medium');
    assert.equal(reasoning.fallbackReasoningLevel(['low', 'high', 'max'], null), 'high');
    assert.equal(reasoning.fallbackReasoningLevel(['none'], 'high'), 'none');
    assert.deepEqual(reasoning.unknownReasoningLevels(['persistent', 'bogus', 'HIGH']), ['bogus']);

    const editorModule = loadTsModule(path.join(__dirname, 'components/ReasoningLevelsEditor.tsx'));
    const ssrDefault = ssr(editorModule.default({ levels: ['low', 'max'], defaultLevel: null, onChange: () => {} }));
    assert.match(ssrDefault, /max（自动）/);
    assert.doesNotMatch(ssrDefault, /支持：|默认：/);
    const ssrNone = ssr(editorModule.default({ levels: ['none'], defaultLevel: null, onChange: () => {} }));
    assert.match(ssrNone, /关闭思考/);
    const ssrEmpty = ssr(editorModule.default({ levels: null, defaultLevel: null, onChange: () => {} }));
    assert.match(ssrEmpty, /继承默认/);

    const EntryModal = loadTsModule(path.join(__dirname, 'components/EntryEditorModal.tsx')).default;
    resetAppHarness();
    let savedRow = null;
    const m2Original = { id: 'm2', context_window: 65536, supported_reasoning_levels: ['max'], default_reasoning_level: 'max', input_modalities: ['text'] };
    const initial = {
        key: 'kimi1', isNew: false, display_name: 'Kimi', enabled: true, preset: 'kimi', upstream: 'https://api.kimi.com/coding/v1',
        web_search: 'note', web_search_note_max: '20', multi_image_tool_mode: '', image_slim_threshold_mb: '',
        image_slim_keep_recent: '', strip_encrypted_reasoning: false, balance: null,
        models: [
            { id: 'm1', context_window: 128000, supported_reasoning_levels: ['low'], default_reasoning_level: null },
            m2Original,
        ],
    };
    await renderElement(() => react.createElement(EntryModal, {
        initial, existingKeys: ['kimi1'], retiredKeys: [], onRefreshKeys: () => {},
        onSave: async (row) => { savedRow = row; return null; }, onClose: () => {},
    }));
    assert.doesNotMatch(html, /批量推理强度|清空批量设置|应用到本入口全部模型/);
    assert.match(html, /推理强度/);
    assert.match(html, /默认推理强度/);
    const fieldLabels = nodes.filter(e => e.type === 'label' && e.props.className === 'model-field')
        .map(l => l.props.children[0].props.children);
    assert.deepEqual(fieldLabels.slice(0, 3), ['模型 ID', '显示名', '上下文窗口']);
    assert.equal(nodes.filter(e => e.props?.className === 'model-field-row').length, 2);

    const levelLabels = () => nodes.filter(e => e.type === 'label' && e.props.className?.includes('reasoning-level-option'));
    assert.equal(levelLabels().length, 16);
    assert.deepEqual(levelLabels().slice(0, 8).map(l => l.props.children[1].props.children),
        ['关闭思考', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra']);
    const modelOptions = (id) => { const all = levelLabels(); return (id === 'm1' ? all.slice(0, 8) : all.slice(8, 16)).map(l => l.props.children[0].props); };

    buttonExact('清空').onClick();
    render();
    assert.match(html, /继承默认/);
    modelOptions('m1')[4].onChange();
    render();
    modelOptions('m1')[5].onChange();
    render();
    byAria('模型 m1 推理强度默认推理强度', 'select').onChange({ target: { value: 'xhigh' } });
    render();
    assert.equal(modelOptions('m2')[0].checked, false);
    assert.equal(modelOptions('m2')[6].checked, true);

    await buttonExact('保存').onClick();
    await tick();
    assert.ok(savedRow);
    assert.deepEqual(savedRow.models[0].supported_reasoning_levels, ['high', 'xhigh']);
    assert.equal(savedRow.models[0].default_reasoning_level, 'xhigh');
    assert.equal(savedRow.models[0].context_window, 128000);
    assert.deepEqual(savedRow.models[1], m2Original);

    const Picker = loadTsModule(path.join(__dirname, 'components/FetchedModelPickerModal.tsx')).default;
    const pickerHtml = ssr(react.createElement(Picker, {
        fetched: [{ id: 'manual-m' }], urlUsed: null, metadataAvailable: false, existingIds: [],
        loading: false, onRefresh: () => {}, onApply: () => {}, onClose: () => {},
    }));
    assert.match(pickerHtml, /元数据服务不可用/);
    assert.doesNotMatch(pickerHtml, /checkbox" disabled/);
    const pickerEnriched = ssr(react.createElement(Picker, {
        fetched: [{ id: 'm' }], urlUsed: 'https://u/v1/models', metadataAvailable: true, metadataEnriched: true,
        existingIds: [], loading: false, onRefresh: () => {}, onApply: () => {}, onClose: () => {},
    }));
    assert.match(pickerEnriched, /已用 models\.dev 补全新模型的空字段/);
    const pickerNoEnrich = ssr(react.createElement(Picker, {
        fetched: [{ id: 'm' }], urlUsed: 'https://u/v1/models', metadataAvailable: true, metadataEnriched: false,
        existingIds: [], loading: false, onRefresh: () => {}, onApply: () => {}, onClose: () => {},
    }));
    assert.match(pickerNoEnrich, /目录可用，未匹配到可补全字段，可手动编辑/);
    assert.doesNotMatch(pickerNoEnrich, /已用 models\.dev/);
    assert.doesNotMatch(pickerNoEnrich, /元数据服务不可用/);

    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const merged = types.mergeSelectedModels(
        [
            { id: 'keep', context_window: 4096, supported_reasoning_levels: ['max'], default_reasoning_level: 'max' },
            { id: 'fill', context_window: null, supported_reasoning_levels: null },
        ],
        ['keep', 'fill'],
        [
            { id: 'keep', contextWindow: 999999, supportedReasoningLevels: ['low', 'high'], defaultReasoningLevel: 'low' },
            { id: 'fill', contextWindow: 65536, supportedReasoningLevels: ['max', 'low'], defaultReasoningLevel: 'max' },
        ],
    );
    assert.equal(merged[0].context_window, 4096);
    assert.deepEqual(merged[0].supported_reasoning_levels, ['max']);
    assert.equal(merged[0].default_reasoning_level, 'max');
    assert.equal(merged[1].context_window, 65536);
    assert.deepEqual(merged[1].supported_reasoning_levels, ['low', 'max']);
    assert.equal(merged[1].default_reasoning_level, 'max');
});


test('行内与抽屉诊断/迁移预检显式传 threadId，不读旧输入闭包也不退化为全量扫描', async () => {
    resetAppHarness();
    inventoryTasks = [
        { threadId: 'task-a', title: '甲任务', project: 'demo', projectSource: 'assignment', cwdExists: true, source: 'normal' },
        { threadId: 'task-b', title: '乙任务', project: 'demo', projectSource: 'assignment', cwdExists: true, source: 'normal' },
    ];
    render();
    await tick();
    navigate('任务');
    await tick();

    byAria('诊断任务 task-a').onClick();
    await tick();
    assert.deepEqual(callArgs('scan_unified').at(-1), { input: 'task-a', includeArchived: false });
    byAria('诊断任务 task-b').onClick();
    await tick();
    assert.deepEqual(callArgs('scan_unified').at(-1), { input: 'task-b', includeArchived: false });
    assert.ok(callArgs('scan_unified').every((c) => c.input !== null));

    const inputBox = () => nodes.find(e => e.type === 'input' && e.props.placeholder?.includes('codex://threads/')).props;
    inputBox().onChange({ target: { value: 'wrong-input-in-box' } });
    render();
    const detailButtons = nodes.filter(e => e.type === 'button' && e.props.className === 'usage-mini-btn' && e.props.children === '详情');
    detailButtons[1].props.onClick();
    await tick();
    button('诊断此任务').onClick();
    await tick();
    assert.deepEqual(callArgs('scan_unified').at(-1), { input: 'task-b', includeArchived: false });

    inputBox().onChange({ target: { value: 'another-wrong-id' } });
    render();
    const detailButtons2 = nodes.filter(e => e.type === 'button' && e.props.className === 'usage-mini-btn' && e.props.children === '详情');
    detailButtons2[1].props.onClick();
    await tick();
    const preCount = callArgs('preview_migration').length;
    nodes.filter(e => e.type === 'button' && [].concat(e.props.children).join('') === '迁移预检').at(-1).props.onClick();
    assert.equal(callArgs('preview_migration').length, preCount + 1);
    assert.deepEqual(callArgs('preview_migration').at(-1), { input: 'task-b' });
    resolvePreview({ currentProvider: 'a', targetProvider: 'b', currentModel: null, targetModel: 'm', providerConflict: false, cwdMissing: false, staleRoots: 0, replay: null, replayError: 'none' });
    await tick();
    await button('关闭').onClick();
    inputBox().onChange({ target: { value: '  pending-input  ' } });
    render();
    events['panel-hidden']?.();
    await tick();
    assert.equal(inputBox().value, '');
    assert.doesNotMatch(html, /上次深度诊断/);
});

test('当前 project 为 null 时严格不回退历史 project，仅当前任务缺失才用历史兜底', () => {
    const pg = loadTsModule(path.join(__dirname, 'projectGrouping.ts'));
    const records = [
        { threadId: 'exists-unassigned', title: '仍在', project: '旧cwd目录名', projectSource: 'assignment', kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-01 10:00:00' },
        { threadId: 'gone-task', title: '已删除', project: '历史项目', projectSource: 'assignment', kinds: { model: true, roots: false }, outcome: 'done', details: [], executedAt: '2026-01-02 10:00:00' },
    ];
    const current = [{ threadId: 'exists-unassigned', project: null, projectSource: null }];
    const resolved = pg.resolveHistoryAttribution(records, current);
    assert.equal(resolved[0].project, null);
    assert.equal(resolved[0].projectSource, null);
    assert.equal(resolved[1].project, '历史项目');
    assert.equal(pg.groupByProject(resolved, (item) => item.project, (item) => item.activity).at(-1).name, pg.UNASSIGNED_PROJECT);
});

function validationReportFixture(overrides = {}, stepStatus = {}) {
    const labels = {
        snapshot: '快照检查', preflight: '预检步骤', migrate: '迁移步骤',
        resume: '续跑步骤', turn: '回合步骤', original: '原任务核对',
    };
    const steps = ['snapshot', 'preflight', 'migrate', 'resume', 'turn', 'original'].map((id) => ({
        id, label: labels[id], status: stepStatus[id] || 'passed',
        detail: id === 'turn' && stepStatus.turn === 'failed' ? '回合被拒绝详情' : 'detail-' + id,
    }));
    return {
        threadId: 'sub-wait', targetProvider: 'openai', targetModel: 'model-x',
        status: 'passed', canApprove: true, originalUnchanged: true,
        startedAt: '2026-01-01 10:00:00', finishedAt: '2026-01-01 10:00:05', steps, ...overrides,
    };
}
async function mountValidationQueue() {
    resetAppHarness();
    queue = {
        codex_running: false, executing: false,
        queue: {
            targetModel: 'model-x', targetProvider: 'openai',
            items: [
                { threadId: 'sub-wait', title: '待验子代理', status: 'pending', requiresValidation: true,
                  migrationFrom: 'custom', targetProvider: 'openai', targetModel: 'model-x' },
                { threadId: 'normal-run', title: '普通待执行', status: 'pending', requiresValidation: false },
            ],
        },
    };
    render();
    await tick();
    navigate('任务');
    await tick();
}
const rowApproveButton = () => {
    const match = nodes.find(e => e.type === 'button' &&
        ['允许执行', '确认验收结果并允许执行', '放行中…'].includes([].concat(e.props.children).join('')));
    assert.ok(match, 'Missing row approve button');
    return match.props;
};
const dialogCloseButtons = () => buttons('关闭').map(e => e.props);

test('canApproveValidationReport 纯函数严格校验全部条件与目标三元组', () => {
    const { canApproveValidationReport } = loadTsModule(path.join(__dirname, 'types.ts'));
    const target = { threadId: 'sub-wait', targetProvider: 'openai', targetModel: 'model-x' };
    const ok = validationReportFixture();
    assert.equal(canApproveValidationReport(target, ok), true);
    assert.equal(canApproveValidationReport(target, null), false);
    assert.equal(canApproveValidationReport(target, { ...ok, status: 'failed' }), false);
    assert.equal(canApproveValidationReport(target, { ...ok, canApprove: false }), false);
    assert.equal(canApproveValidationReport(target, { ...ok, originalUnchanged: false }), false);
    assert.equal(canApproveValidationReport(target, { ...ok, threadId: 'other' }), false);
    assert.equal(canApproveValidationReport(target, { ...ok, targetProvider: 'other' }), false);
    assert.equal(canApproveValidationReport(target, { ...ok, targetModel: 'model-y' }), false);
});

test('副本验收开始前零联网、运行中防重入禁关闭、通过后严格放行且不自动执行', async () => {
    await mountValidationQueue();
    assert.equal(nodes.filter(e => e.type === 'button' && ['允许执行', '确认验收结果并允许执行'].includes(e.props.children)).length, 1);
    assert.equal(rowApproveButton().disabled, true);
    assert.equal(rowApproveButton().title, '请先完成副本验收并查看通过报告');
    assert.equal(callArgs('approve_subagent_migration').length, 0);

    byAria('副本验收 sub-wait').onClick();
    render();
    assert.ok(dialog());
    assert.equal(callArgs('validate_subagent_migration').length, 0, '打开提示后未点开始就联网');
    assert.match(html, /最小续跑会将该任务副本的上下文发送给目标上游；原任务不修改/);
    assert.match(html, /openai/);
    assert.match(html, /model-x/);
    const orderedIds = ['snapshot', 'preflight', 'migrate', 'resume', 'turn', 'original'];
    assert.deepEqual(orderedIds.map(id => html.indexOf('data-step="' + id + '"')),
        orderedIds.map(id => html.indexOf('data-step="' + id + '"')).filter(Boolean));
    assert.ok(html.indexOf('data-step="snapshot"') < html.indexOf('data-step="original"'));

    let finishValidation;
    validationMock = () => new Promise(resolve => { finishValidation = resolve; });
    const startBtn = buttonExact('开始副本验收');
    const runPromise = startBtn.onClick();
    buttonExact('开始副本验收').onClick();
    await tick();
    assert.equal(callArgs('validate_subagent_migration').length, 1, '并发点击只能发一次 IPC');
    assert.deepEqual(callArgs('validate_subagent_migration')[0], {
        threadId: 'sub-wait', targetProvider: 'openai', targetModel: 'model-x',
    });
    for (const b of dialogCloseButtons()) assert.equal(b.disabled, true);
    dialogCloseButtons()[0].onClick();
    render();
    assert.ok(dialog(), '验收运行中点击关闭也必须保留弹窗');

    const shuffled = validationReportFixture();
    shuffled.steps = [...shuffled.steps].reverse();
    finishValidation(shuffled);
    await runPromise;
    await tick();
    assert.match(html, /验收通过/);
    assert.match(html, /原任务未变化/);
    const positions = orderedIds.map(id => html.indexOf('data-step="' + id + '"'));
    assert.ok(positions.every((pos, i) => pos > 0 && (i === 0 || positions[i - 1] < pos)), '六步固定顺序');
    assert.equal((html.match(/data-status="passed"/g) || []).length, 6);
    assert.equal(callArgs('validate_subagent_migration').length, 1);

    dialogCloseButtons()[0].onClick();
    render();
    assert.equal(dialog(), undefined);
    byAria('查看验收报告 sub-wait');
    assert.equal(rowApproveButton().disabled, false);
    assert.equal(rowApproveButton().children, '确认验收结果并允许执行');
    assert.equal(callArgs('approve_subagent_migration').length, 0);
    assert.equal(callArgs('execute_auto_repair_now').length, 0);

    await rowApproveButton().onClick();
    await tick();
    await tick();
    assert.deepEqual(callArgs('approve_subagent_migration'), [{ threadIds: ['sub-wait'] }]);
    assert.equal(callArgs('execute_auto_repair_now').length, 0);
});

test('turn 失败、originalUnchanged=false、目标不匹配均禁止 approve', async () => {
    const runScenario = async (report, markerRe, extraRegexes = []) => {
        await mountValidationQueue();
        validationMock = async () => report;
        byAria('副本验收 sub-wait').onClick();
        render();
        await buttonExact('开始副本验收').onClick();
        await tick();
        await tick();
        assert.match(html, markerRe);
        for (const re of extraRegexes) assert.match(html, re);
        if (extraRegexes.length > 0) {
            await button('重新验收').onClick();
            await tick();
            assert.equal(callArgs('validate_subagent_migration').length, 2, '点击重新验收应发起新一次验收');
            assert.match(html, /验收失败/, 'mock 仍返回失败报告时仍保持失败态');
        }
        dialogCloseButtons()[0].onClick();
        render();
        assert.equal(rowApproveButton().disabled, true);
        await rowApproveButton().onClick();
        await tick();
        assert.equal(callArgs('approve_subagent_migration').length, 0);
        assert.equal(callArgs('execute_auto_repair_now').length, 0);
    };
    await runScenario(
        validationReportFixture({ status: 'failed', canApprove: false, originalUnchanged: true },
            { turn: 'failed', original: 'skipped' }),
        /验收失败/,
        [/回合被拒绝详情/, /data-status="failed"/, /data-status="skipped"/, /status-idle/, /重新验收/]);
    assert.ok(!dialog(), '弹窗已关闭');

    await runScenario(validationReportFixture({ originalUnchanged: false }), /原任务已变化（originalUnchanged=false），禁止放行执行/);
    assert.doesNotMatch(html, /class="msg ok"[^>]*>验收通过/);

    await runScenario(validationReportFixture({ targetModel: 'model-mismatch' }), /报告目标与当前队列项不一致，不可放行执行/);
});

test('队列目标变化使旧报告失效且 approve 失败显示错误', async () => {
    await mountValidationQueue();
    validationMock = async () => validationReportFixture();
    byAria('副本验收 sub-wait').onClick();
    render();
    await buttonExact('开始副本验收').onClick();
    await tick();
    await tick();
    dialogCloseButtons()[0].onClick();
    render();
    assert.equal(rowApproveButton().disabled, false);

    queue.queue.items[0].targetModel = 'model-new';
    events['auto-repair-changed']?.();
    await tick();
    await tick();
    assert.equal(rowApproveButton().disabled, true, '队列 targetModel 变化后旧报告不得复用');
    await rowApproveButton().onClick();
    assert.equal(callArgs('approve_subagent_migration').length, 0);

    queue.queue.items[0].targetModel = 'model-x';
    events['auto-repair-changed']?.();
    await tick();
    assert.equal(rowApproveButton().disabled, false);

    const apiCore = mocks['@tauri-apps/api/core'];
    const originalInvoke = apiCore.invoke;
    apiCore.invoke = async (cmd, args) => {
        if (cmd === 'approve_subagent_migration') {
            calls.push({ cmd, args });
            throw 'approve-denied';
        }
        return originalInvoke(cmd, args);
    };
    try {
        await rowApproveButton().onClick();
        await tick();
        assert.equal(callArgs('approve_subagent_migration').length, 1);
        assert.match(html, /approve-denied/);
        assert.equal(callArgs('execute_auto_repair_now').length, 0);
    } finally {
        apiCore.invoke = originalInvoke;
    }
});

test('AboutPage macOS 需手动下载提供 release_url 入口且失败信息为错误样式', async () => {
    const AboutPage = loadTsModule(path.join(__dirname, 'pages/AboutPage.tsx')).default;
    const urls = [];
    const baseProps = {
        busy: false, onCheck: () => {}, onDownload: () => {}, onInstall: () => {},
        onOpenExternal: (url) => urls.push(url), compatReport: null, compatBusy: false,
        compatCopied: false, onRunCompatCheck: () => {}, onCopyCompatSummary: () => {}, section: 'about',
    };
    const appInfo = {
        version: '1.2.0', product: 'Codex Switch', repository: 'weyham/cx-switch',
        update_source: 'GitHub Releases', update_status: '需手动下载', update_note: '当前平台需要从 Release 页面手动下载。',
        available_version: '1.3.0', release_url: 'https://github.com/weyham/cx-switch/releases/tag/v1.3.0',
    };
    await renderElement(() => react.createElement(AboutPage, {
        ...baseProps, appInfo, message: '当前平台需要从 Release 页面手动下载。',
    }));
    assert.match(html, /class="msg ok"/);
    button('前往 Release 页面手动下载').onClick();
    assert.deepEqual(urls, ['https://github.com/weyham/cx-switch/releases/tag/v1.3.0']);

    resetAppHarness();
    await renderElement(() => react.createElement(AboutPage, {
        ...baseProps, appInfo: { ...appInfo, update_status: '检查失败' }, message: '下载更新失败：校验不通过',
    }));
    assert.match(html, /class="msg err"/);
    assert.doesNotMatch(html, /class="msg ok"/);

    resetAppHarness();
    await renderElement(() => react.createElement(AboutPage, {
        ...baseProps, appInfo: { ...appInfo, update_status: '检查失败', update_note: '校验失败详情' }, message: '更新链路未完成或校验失败，已安全停止。',
    }));
    assert.match(html, /class="msg err"/);
});

test('reasoning 字段经配置行转换、导入导出与默认回退不丢失', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const cfg = {
        listen: '127.0.0.1:8788', log_level: 'info', log_file: '', orphan_header: true,
        entry_order: ['b', 'a'],
        entries: {
            a: { display_name: 'A', enabled: true, upstream: 'https://a.example/v1', models: [], compat: {} },
            b: {
                display_name: 'B', enabled: true, upstream: 'https://b.example/v1', compat: {},
                models: [
                    { id: 'm1', context_window: 128000, supported_reasoning_levels: ['max', 'low'], default_reasoning_level: 'max', input_modalities: ['text', 'image'] },
                    { id: 'm2', supported_reasoning_levels: ['low', 'medium'], default_reasoning_level: 'ultra' },
                ],
            },
        },
    };
    const rows = types.toEntryRows(cfg);
    assert.deepEqual(rows.map((r) => r.key), ['b', 'a']);
    assert.deepEqual(rows[0].models[0].supported_reasoning_levels, ['max', 'low']);
    assert.deepEqual(rows[0].models[0].input_modalities, ['text', 'image']);
    const roundtrip = types.toConfig(rows, cfg);
    const saved = roundtrip.entries.b.models;
    assert.deepEqual(saved[0].supported_reasoning_levels, ['low', 'max']);
    assert.equal(saved[0].default_reasoning_level, 'max');
    assert.equal(saved[1].default_reasoning_level, 'medium');
    const exported = types.exportRoutesPayload(rows);
    assert.ok(!/api_key|apiKey/i.test(exported));
    const imported = types.parseRoutesImport(exported);
    assert.deepEqual(imported.b.models[0].supported_reasoning_levels, ['low', 'max']);
    assert.deepEqual(imported.b.models[0].input_modalities, ['text', 'image']);
});

test('严重程度纯函数 critical/warning/null 优先级与边界', () => {
    const { taskSeverity } = loadTsModule(path.join(__dirname, 'repairSeverity.ts'));
    const base = {
        lineageBreaksCount: 0, providerMismatch: null, modelMismatch: null, cwdExists: true,
        staleRootsCount: 0, oversizedImages: 0, hasComplexCheckpoint: false, isParentOfOthers: false,
    };
    assert.equal(taskSeverity({ ...base }), null);
    assert.equal(taskSeverity({ ...base, lineageBreaksCount: 1 }), 'critical');
    assert.equal(taskSeverity({ ...base, providerMismatch: 'custom' }), 'critical');
    assert.equal(taskSeverity({ ...base, modelMismatch: 'old' }), 'critical');
    assert.equal(taskSeverity({ ...base, cwdExists: false }), 'critical');
    assert.equal(taskSeverity({ ...base, staleRootsCount: 1 }), 'warning');
    assert.equal(taskSeverity({ ...base, oversizedImages: 1 }), 'warning');
    assert.equal(taskSeverity({ ...base, hasComplexCheckpoint: true }), 'warning');
    assert.equal(taskSeverity({ ...base, isParentOfOthers: true }), 'warning');
    assert.equal(taskSeverity({ ...base, providerMismatch: 'custom', staleRootsCount: 3, cwdExists: false }), 'critical');
});

test('诊断行严重程度配色与当前筛选摘要（深扫为空不回退盘点计数）', async () => {
    resetAppHarness();
    const base = {
        project: 'demo', projectSource: 'assignment', cwdExists: true, archived: false, source: 'normal',
        modelProvider: 'openai', modelMismatch: null, providerMismatch: null,
        staleRootsCount: 0, lineageBreaksCount: 0, oversizedImages: 0,
        hasComplexCheckpoint: false, isParentOfOthers: false,
    };
    inventoryTasks = [
        { ...base, threadId: 'r-prov', title: '仅提供商冲突', modelProvider: 'custom', providerMismatch: 'custom' },
        { ...base, threadId: 'r-model', title: '模型失效项', modelMismatch: 'old-model' },
        { ...base, threadId: 'r-lineage', title: '血缘断链项', lineageBreaksCount: 2 },
        { ...base, threadId: 'r-cwd', title: '目录不存在项', cwdExists: false },
        { ...base, threadId: 'r-both', title: '混合冲突项', modelProvider: 'custom', providerMismatch: 'custom', staleRootsCount: 1 },
        { ...base, threadId: 'w-img', title: '图片项', oversizedImages: 2 },
        { ...base, threadId: 'w-roots', title: '失效根项', staleRootsCount: 1 },
        { ...base, threadId: 'w-complex', title: '复杂检查点项', hasComplexCheckpoint: true },
        { ...base, threadId: 'w-parent', title: '被引用项', isParentOfOthers: true },
        { ...base, threadId: 'n-ok', title: '正常任务' },
        { ...base, threadId: 'arch-prov', title: '归档提供商冲突', modelProvider: 'custom', providerMismatch: 'custom', archived: true },
    ];
    tasks = [];
    render();
    await tick();
    navigate('任务');
    await tick();
    await button('深度诊断').onClick();
    await tick();
    const rowHtml = (title) => {
        const row = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' &&
            e.props.className.split(' ')[0] === 'tc-row' && ssr(e).includes(title));
        assert.ok(row, 'missing row ' + title);
        return ssr(row);
    };
    assert.match(rowHtml('仅提供商冲突'), /tc-row tc-row-critical/);
    assert.match(rowHtml('仅提供商冲突'), /chip error-chip">提供商失效</);
    assert.match(rowHtml('模型失效项'), /chip error-chip">模型失效</);
    assert.match(rowHtml('血缘断链项'), /chip error-chip">血缘断链 ×2</);
    assert.match(rowHtml('目录不存在项'), /chip error-chip">工作目录不存在</);
    const bothHtml = rowHtml('混合冲突项');
    assert.match(bothHtml, /tc-row tc-row-critical/);
    assert.match(bothHtml, /chip error-chip">提供商失效</);
    assert.match(bothHtml, /chip warn-chip">目录失效</);
    assert.match(rowHtml('图片项'), /tc-row tc-row-warning/);
    assert.match(rowHtml('图片项'), /chip warn-chip">图片瘦身 ×2</);
    assert.match(rowHtml('失效根项'), /tc-row tc-row-warning/);
    assert.match(rowHtml('失效根项'), /chip warn-chip">目录失效</);
    assert.match(rowHtml('复杂检查点项'), /chip warn-chip">复杂检查点</);
    assert.match(rowHtml('被引用项'), /chip warn-chip">被其他任务引用</);
    assert.match(rowHtml('正常任务').slice(0, 80), /class="tc-row"/);
    assert.match(html, /当前筛选：独立可修复 0 项 · 需更改提供商 2 项/);
    assert.doesNotMatch(html, /未发现待修复问题/);
    assert.doesNotMatch(html, /上次深度诊断.*独立可修复 [1-9]/);
    assert.match(html, /默认目标模型 selected-model/);

    tasks = [task('r-model', { modelMismatch: 'old-model' })];
    await button('深度诊断').onClick();
    await tick();
    assert.match(html, /当前筛选：独立可修复 1 项 · 需更改提供商 2 项/);
    assert.equal(box('模型失效项').checked, true);
    assert.equal(box('模型失效项').disabled, false);

    const provSelect = () => nodes.find(e => e.type === 'select' && e.props['aria-label'] === '提供商筛选').props;
    provSelect().onChange({ target: { value: 'custom' } });
    render();
    assert.match(html, /当前筛选：独立可修复 0 项 · 需更改提供商 2 项/);
    assert.doesNotMatch(html, /模型失效项/);
});

async function mountProviderModal(taskList, onSuccess) {
    const modal = loadTsModule(path.join(__dirname, 'components/ChangeProviderModal.tsx')).default;
    resetAppHarness();
    const results = [];
    await renderElement(() => react.createElement(modal, {
        tasks: taskList,
        registeredProviders: [{ id: 'openai', name: 'OpenAI', isActive: true }],
        defaultProvider: 'openai', codexRunning: false,
        onClose: () => {},
        onSuccess: (report, tp) => { results.push({ report, tp }); onSuccess?.(report, tp); },
    }));
    return results;
}
function mixedTasks(rCount, sCount) {
    return [
        ...Array.from({ length: rCount }, (_, i) => ({ threadId: 'r-' + i, title: '普通' + i, source: 'normal' })),
        ...Array.from({ length: sCount }, (_, i) => ({ threadId: 's-' + i, title: '子' + i, source: 'subagent' })),
    ];
}
async function confirmMixedSubmit() {
    byAria('单独确认子代理风险', 'input').onChange({ target: { checked: true } });
    render();
    const btn = button('按顺序入队');
    assert.equal(btn.disabled, false);
    await btn.onClick();
    await tick();
    await tick();
}

test('混合更改提供商确认后严格按普通批到子代理批串行入队并合并一次结果', async () => {
    const results = await mountProviderModal(mixedTasks(2, 3));
    assert.match(html, /按顺序入队（普通 2 → 子代理 3）/);
    enqueueProviderChangeMock = (args) => {
        assert.equal(args.threadIds.includes('r-0') && args.threadIds.includes('s-0'), false, '绝不混批');
        if (args.threadIds[0].startsWith('r-')) {
            return { enqueued: 1, skipped: [{ threadId: 'r-1', reason: '已是目标提供商' }] };
        }
        return { enqueued: 3, skipped: [] };
    };
    await confirmMixedSubmit();
    assert.deepEqual(callArgs('enqueue_provider_change').map(c => c.threadIds), [['r-0', 'r-1'], ['s-0', 's-1', 's-2']]);
    assert.equal(results.length, 1);
    assert.equal(results[0].tp, 'openai');
    assert.deepEqual(results[0].report, {
        enqueued: 4,
        skipped: [{ threadId: 'r-1', reason: '已是目标提供商' }],
    });
    assert.equal(callArgs('approve_subagent_migration').length, 0);
});

test('普通批 throw 时显示错误并保留弹窗且完全不调用第二批', async () => {
    const results = await mountProviderModal(mixedTasks(2, 2));
    enqueueProviderChangeMock = () => Promise.reject('regular-boom');
    await confirmMixedSubmit();
    assert.equal(callArgs('enqueue_provider_change').length, 1);
    assert.deepEqual(callArgs('enqueue_provider_change')[0].threadIds, ['r-0', 'r-1']);
    assert.equal(results.length, 0);
    assert.ok(dialog());
    assert.match(html, /普通任务批入队失败/);
    assert.match(html, /regular-boom/);
    assert.equal(callArgs('approve_subagent_migration').length, 0);
});

test('普通批 enqueued=0 时不提交子代理并把子代理全部标为停止未入队', async () => {
    const results = await mountProviderModal(mixedTasks(2, 3));
    enqueueProviderChangeMock = () => ({
        enqueued: 0,
        skipped: [{ threadId: 'r-0', reason: '已是目标提供商' }],
    });
    await confirmMixedSubmit();
    assert.equal(callArgs('enqueue_provider_change').length, 1);
    assert.equal(results.length, 1);
    assert.equal(results[0].report.enqueued, 0);
    assert.equal(results[0].report.skipped.length, 4);
    const subSkipped = results[0].report.skipped.filter(x => x.threadId.startsWith('s-'));
    assert.deepEqual(subSkipped.map(x => x.threadId), ['s-0', 's-1', 's-2']);
    for (const item of subSkipped) {
        assert.equal(item.reason, '普通任务均未入队，已停止后续子代理提交');
    }
    assert.equal(callArgs('approve_subagent_migration').length, 0);
});

test('子代理批 throw 时不重复普通批并把子代理未入队原因合并进报告', async () => {
    const results = await mountProviderModal(mixedTasks(2, 3));
    enqueueProviderChangeMock = (args) => {
        if (args.threadIds[0].startsWith('r-')) return { enqueued: 2, skipped: [] };
        return Promise.reject('sub-boom');
    };
    await confirmMixedSubmit();
    assert.deepEqual(callArgs('enqueue_provider_change').map(c => c.threadIds), [['r-0', 'r-1'], ['s-0', 's-1', 's-2']]);
    assert.equal(results.length, 1);
    assert.equal(results[0].report.enqueued, 2);
    assert.deepEqual(results[0].report.skipped, [
        { threadId: 's-0', title: '子0', reason: '未入队：sub-boom' },
        { threadId: 's-1', title: '子1', reason: '未入队：sub-boom' },
        { threadId: 's-2', title: '子2', reason: '未入队：sub-boom' },
    ]);
    assert.equal(callArgs('approve_subagent_migration').length, 0);
});

test('行内子代理来源 chip 与项目名继承自父任务可同时展示且不算严重程度', async () => {
    resetAppHarness();
    inventoryTasks = [
        { threadId: 'sub-inherit', title: '子代理继承项', source: 'subagent', project: 'Alpha',
          projectSource: 'parent', parentThreadId: 'p1', cwdExists: true, archived: false },
        { threadId: 'normal-ok', title: '普通归属项', source: 'normal', project: 'Alpha',
          projectSource: 'assignment', cwdExists: true, archived: false },
    ];
    render();
    await tick();
    navigate('任务');
    await tick();
    const rowHtml = (title) => {
        const row = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' &&
            e.props.className.split(' ')[0] === 'tc-row' && ssr(e).includes(title));
        return ssr(row);
    };
    const subRow = rowHtml('子代理继承项');
    assert.match(subRow, /子代理 \/ fork/);
    assert.match(subRow, /项目名继承自父任务/);
    assert.match(subRow.slice(0, 60), /class="tc-row"/);
    assert.doesNotMatch(subRow, /tc-row-critical|tc-row-warning/);
    assert.doesNotMatch(rowHtml('普通归属项'), /子代理 \/ fork/);
});

test('排队任务 checkbox 可选用于归档删除，但禁止重复修复/迁移/图片/cwd 入队', async () => {
    resetAppHarness();
    inventoryTasks = [
        { threadId: 'q-pend', title: '排队普通任务', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'custom', cwdExists: true, archived: false,
          oversizedImages: 2, modelMismatch: 'old-a' },
        { threadId: 'q-val', title: '待验子代理排队', project: 'demo', projectSource: 'assignment',
          source: 'subagent', modelProvider: 'custom', cwdExists: false, archived: false,
          oversizedImages: 3, requiresValidation: true },
    ];
    queue = {
        codex_running: false, executing: false,
        queue: {
            targetModel: 'selected-model', targetProvider: 'openai',
            items: [
                { threadId: 'q-pend', title: '排队普通任务', status: 'pending' },
                { threadId: 'q-val', title: '待验子代理排队', status: 'pending', requiresValidation: true },
            ],
        },
    };
    tasks = [];
    render();
    await tick();
    navigate('任务');
    await tick();
    await tick();

    assert.ok(box('排队普通任务'), '排队普通任务 checkbox 必须渲染');
    assert.ok(box('待验子代理排队'), 'requiresValidation 任务 checkbox 必须渲染');
    assert.equal(box('排队普通任务').disabled, false);
    assert.equal(box('待验子代理排队').disabled, false);

    toggle('排队普通任务');
    toggle('待验子代理排队');
    assert.equal(box('排队普通任务').checked, true);
    assert.match(html, /已选 2 \/ 2 · 其中排队 2/);
    assert.equal(button('更改提供商 (0)').disabled, true);
    button('更改提供商 (0)').onClick();
    render();
    assert.equal(dialog(), undefined);

    const repairBtn = buttons('修复所选 (0)')[0];
    assert.ok(repairBtn, '修复按钮计数应为 0');
    assert.equal(repairBtn.props.disabled, true);
    await repairBtn.props.onClick();
    assert.equal(callArgs('enqueue_unified_repairs').length, 0);
    assert.equal(buttonExact('图片瘦身预览').disabled, true);
    buttonExact('图片瘦身预览').onClick();
    render();
    assert.equal(dialog(), undefined);
    assert.equal(callArgs('list_thread_images').length, 0);
    assert.equal(buttons('修复工作目录').length, 0);
    assert.equal(callArgs('enqueue_provider_change').length, 0);
    assert.equal(callArgs('enqueue_image_slim').length, 0);
    assert.equal(callArgs('enqueue_cwd_repair').length, 0);

    assert.equal(buttonExact('归档').disabled, false);
    await buttonExact('归档').onClick();
    await tick();
    const archiveCalls = callArgs('manage_codex_tasks').filter(c => c.action === 'archive');
    assert.equal(archiveCalls.length, 1);
    assert.deepEqual(new Set(archiveCalls[0].threadIds), new Set(['q-pend', 'q-val']));

    assert.equal(buttonExact('删除').disabled, false);
    buttonExact('删除').onClick();
    render();
    assert.ok(dialog());
    assert.match(html, /其中 2 个任务仍在队列中，删除成功后将同时取消对应队列项；删除失败或中止则保留队列项/);
    const invBefore = callArgs('list_codex_tasks').length;
    await buttonExact('确认删除').onClick();
    await tick();
    await tick();
    const deleteCalls = callArgs('manage_codex_tasks').filter(c => c.action === 'delete');
    assert.equal(deleteCalls.length, 1);
    assert.deepEqual(new Set(deleteCalls[0].threadIds), new Set(['q-pend', 'q-val']));
    assert.ok(callArgs('list_codex_tasks').length > invBefore, '删除后必须重新 loadInventory');
    assert.equal(callArgs('cancel_auto_repair_item').length, 0, 'UI 不得自行取消队列项');
});

test('全选与项目全选包含排队任务时各动作资格隔离且非排队流程不回归', async () => {
    resetAppHarness();
    inventoryTasks = [
        { threadId: 'q-img', title: '排队图片项', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'openai', cwdExists: false, archived: false, oversizedImages: 4 },
        { threadId: 'n-fix', title: '普通修复项', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 1 },
        { threadId: 'n-other', title: '普通其他项', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 0 },
    ];
    tasks = [task('n-fix', { modelMismatch: 'old-model', oversizedImages: 1 })];
    queue = {
        codex_running: false, executing: false,
        queue: { targetModel: 'selected-model', items: [{ threadId: 'q-img', title: '排队图片项', status: 'pending' }] },
    };
    render();
    await tick();
    navigate('任务');
    await tick();
    await tick();

    await button('深度诊断').onClick();
    await tick();
    byAria('全选项目 demo', 'input').onChange();
    render();
    assert.equal(box('排队图片项').checked, true);
    assert.equal(box('普通修复项').checked, true);
    assert.match(html, /已选 3 \/ 3 · 其中排队 1/);
    assert.equal(button('更改提供商 (2)').disabled, false);
    button('更改提供商 (2)').onClick();
    render();
    assert.ok(dialog(), '非排队的 2 个任务可正常打开更改提供商弹窗');
    assert.match(html, /更改提供商（2 个任务）/);
    dialog().props.onCancel();
    render();

    assert.equal(buttonExact('图片瘦身预览').disabled, true);
    assert.equal(buttonExact('图片瘦身预览').title, '图片瘦身需逐任务预览，请每次只选择 1 个任务');
    buttonExact('图片瘦身预览').onClick();
    render();
    assert.equal(dialog(), undefined);
    assert.equal(callArgs('enqueue_image_slim').length, 0);
    assert.equal(buttons('修复工作目录').length, 0, '排队任务即使 cwdExists=false 也不进 cwd 修复');
    assert.equal(buttonExact('删除').disabled, false);
    assert.equal(buttonExact('归档').disabled, false);

    // 顶部全选切换：取消全选再全选均正确保留/清除排队项
    byAria('全选', 'input').onChange();
    render();
    assert.equal(box('排队图片项').checked, false);
    byAria('全选', 'input').onChange();
    render();
    assert.equal(box('排队图片项').checked, true);
    assert.equal(button('修复所选 (1)').disabled, false);
    await button('修复所选 (1)').onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_unified_repairs').at(-1), { threadIds: ['n-fix'] });
});

function imgItem(id, extra = {}) {
    return {
        imageId: id, shardRef: 'shard-a', timestamp: '2026-10-01T12:00:00Z',
        mime: 'image/png', byteSize: 131072, width: 1024, height: 768,
        thumbnailDataUrl: 'data:image/png;base64,' + id, defaultAction: 'slim',
        writable: true, ...extra,
    };
}
async function mountImageDialog(props = {}) {
    const modal = loadTsModule(path.join(__dirname, 'components/ImageSlimSelectionDialog.tsx')).default;
    calls.length = 0;
    const done = [];
    let closed = 0;
    await renderElement(() => react.createElement(modal, {
        threadId: 'task-img', title: '图片任务', shardFormat: '.jsonl',
        onClose: () => { closed += 1; },
        onDone: (r) => done.push(r),
        ...props,
    }));
    await tick();
    return { done, closedCount: () => closed };
}
const submitImageBtn = () => buttonExact('确认入队（不自动执行）');

test('图片分页 12 张、跨页保留选择、稀疏 overrides 与缩略图字段渲染', async () => {
    const p1 = Array.from({ length: 12 }, (_, i) => imgItem('img-' + i, {
        defaultAction: i < 6 ? 'slim' : 'keep',
        writable: i !== 6,
    }));
    const p2 = [imgItem('img-12', { defaultAction: 'slim' }), imgItem('img-13', { defaultAction: 'keep' })];
    imageListMock = (args) => args.cursor === 'cursor-2'
        ? { threadId: args.threadId, items: p2, nextCursor: null, sourceFingerprint: 'fp-1', writable: true }
        : { threadId: args.threadId, items: p1, nextCursor: 'cursor-2', sourceFingerprint: 'fp-1', writable: true };
    const ctx = await mountImageDialog();
    assert.deepEqual(callArgs('list_thread_images')[0], { threadId: 'task-img', cursor: null, pageSize: 12 });
    assert.equal(nodes.filter(e => e.props && e.props['data-image-id']).length, 12);
    assert.match(html, /data:image\/png;base64,img-0/);
    assert.match(html, /128\.0 KB/);
    assert.match(html, /2026-10-01T12:00:00Z/);
    assert.match(html, /1024×768/);
    assert.match(html, /默认：瘦身/);
    assert.match(html, /默认：保留/);
    assert.match(html, /只读/);
    assert.equal(byAria('瘦身图片 img-6', 'button').disabled, true);
    assert.match(html, /第 1 页/);
    assert.match(html, /还有下一页/);
    assert.match(html, /共选择瘦身 6 \/ 保留 6/);

    byAria('保留图片 img-1', 'button').onClick();
    render();
    assert.match(html, /共选择瘦身 5 \/ 保留 7/);
    byAria('瘦身图片 img-1', 'button').onClick();
    render();
    assert.match(html, /共选择瘦身 6 \/ 保留 6/);
    byAria('保留图片 img-1', 'button').onClick();
    byAria('瘦身图片 img-6', 'button').onClick();
    render();
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);

    buttonExact('下一步').onClick();
    await tick();
    await tick();
    assert.deepEqual(callArgs('list_thread_images')[1], { threadId: 'task-img', cursor: 'cursor-2', pageSize: 12 });
    assert.match(html, /第 2 页/);
    assert.match(html, /没有下一页/);
    assert.equal(buttonExact('下一步').disabled, true);
    assert.match(html, /共选择瘦身 6 \/ 保留 8/);
    byAria('保留图片 img-12', 'button').onClick();
    render();
    assert.match(html, /共选择瘦身 5 \/ 保留 9/);

    buttonExact('上一步').onClick();
    await tick();
    await tick();
    assert.equal(byAria('保留图片 img-1', 'button').disabled, false);
    assert.match(html, /共选择瘦身 5 \/ 保留 9/);
    assert.match(html, /data-image-id="img-1" data-action="keep"/);
    buttonExact('下一步').onClick();
    await tick();
    await tick();
    assert.match(html, /data-image-id="img-12" data-action="keep"/);

    await submitImageBtn().onClick();
    await tick();
    const enq = callArgs('enqueue_image_slim_selection');
    assert.equal(enq.length, 1);
    assert.equal(enq[0].threadId, 'task-img');
    assert.equal(enq[0].sourceFingerprint, 'fp-1');
    assert.deepEqual(enq[0].overrides, [
        { imageId: 'img-1', action: 'keep' },
        { imageId: 'img-12', action: 'keep' },
    ]);
    assert.equal(ctx.done.length, 1);
    assert.equal(ctx.done[0].enqueued, 1);
});

test('页面级全部保留/恢复默认/全部瘦身与仅写 slim 才可提交', async () => {
    imageListMock = (args) => args.cursor === 'c2'
        ? { threadId: 'task-img', items: [imgItem('b1', { defaultAction: 'slim' })],
            nextCursor: null, sourceFingerprint: 'fp-a', writable: true }
        : { threadId: 'task-img', items: [
            imgItem('a1', { defaultAction: 'slim' }), imgItem('a2', { defaultAction: 'slim' }),
            imgItem('a3', { defaultAction: 'keep' }), imgItem('ro', { defaultAction: 'keep', writable: false }),
        ], nextCursor: 'c2', sourceFingerprint: 'fp-a', writable: true };
    await mountImageDialog();
    buttonExact('本页全部保留').onClick();
    render();
    assert.match(html, /共选择瘦身 0 \/ 保留 4/);
    assert.equal(submitImageBtn().disabled, true);
    assert.match(html, /当前没有可写且最终选择「瘦身」的图片/);
    byAria('保留图片 ro', 'button').onClick();
    render();
    assert.equal(byAria('保留图片 ro', 'button').disabled, true);

    buttonExact('恢复本页默认').onClick();
    render();
    assert.match(html, /共选择瘦身 2 \/ 保留 2/);
    assert.equal(submitImageBtn().disabled, false);
    buttonExact('下一步').onClick();
    await tick();
    await tick();
    buttonExact('本页全部保留').onClick();
    render();
    assert.match(html, /共选择瘦身 2 \/ 保留 3/);
    assert.equal(submitImageBtn().disabled, false, '跨页仍有 slim 项应保持可提交');
    await submitImageBtn().onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_image_slim_selection')[0].overrides, [{ imageId: 'b1', action: 'keep' }]);

    const ctx2 = await mountImageDialog();
    assert.ok(ctx2);
    buttonExact('本页全部瘦身').onClick();
    render();
    await submitImageBtn().onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_image_slim_selection').at(-1).overrides, [{ imageId: 'a3', action: 'slim' }]);
});

test('只读 .zst、writable=false、无图片、加载失败状态明确且不可误提交', async () => {
    imageListMock = () => ({ threadId: 'task-img', items: [imgItem('z1')], nextCursor: null, sourceFingerprint: 'fp-z', writable: true });
    await mountImageDialog({ shardFormat: '.jsonl.zst' });
    assert.match(html, /\.zst 压缩分片为只读预览/);
    assert.equal(byAria('瘦身图片 z1', 'button').disabled, true);
    assert.equal(byAria('保留图片 z1', 'button').disabled, true);
    assert.equal(submitImageBtn().disabled, true);
    await submitImageBtn().onClick();
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);

    imageListMock = () => ({ threadId: 'task-img', items: [imgItem('r1', { writable: false, defaultAction: 'slim' })],
        nextCursor: null, sourceFingerprint: 'fp-r', writable: false });
    await mountImageDialog();
    assert.match(html, /只读（writable=false）|只读预览/);
    assert.equal(submitImageBtn().disabled, true);
    await submitImageBtn().onClick();
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);

    imageListMock = () => ({ threadId: 'task-img', items: [], nextCursor: null, sourceFingerprint: 'fp-e', writable: true });
    await mountImageDialog();
    assert.match(html, /没有可预览的图片/);
    assert.equal(submitImageBtn().disabled, true);

    let attempt = 0;
    imageListMock = () => {
        attempt += 1;
        if (attempt === 1) throw new Error('预览读取失败');
        return { threadId: 'task-img', items: [imgItem('ok1')], nextCursor: null, sourceFingerprint: 'fp-ok', writable: true };
    };
    await mountImageDialog();
    assert.match(html, /加载图片预览失败/);
    assert.match(html, /预览读取失败/);
    assert.equal(submitImageBtn().disabled, true);
    buttonExact('重试加载').onClick();
    await tick();
    await tick();
    assert.equal(submitImageBtn().disabled, false);
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);

    resetAppHarness();
    imageListMock = () => ({ threadId: 't-close', items: [imgItem('c1')], nextCursor: null, sourceFingerprint: 'fp-c', writable: true });
    inventoryTasks = [{ threadId: 't-close', title: '关闭测试项', project: 'demo', projectSource: 'assignment',
        source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 3 }];
    render();
    await tick();
    navigate('任务');
    await tick();
    byAria('图片瘦身预览 t-close').onClick();
    await tick();
    assert.ok(dialog());
    assert.equal(callArgs('list_thread_images').length, 1);
    dialog().props.onCancel();
    render();
    assert.equal(dialog(), undefined);
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);
    byAria('图片瘦身预览 t-close').onClick();
    await tick();
    assert.ok(dialog());
    assert.equal(callArgs('list_thread_images').length, 2, '重新打开必须重新加载预览');
    assert.equal(callArgs('enqueue_image_slim').length, 0);
});

test('指纹变化提示重新预览且不自动重试，成功后入队不执行并防重复点击', async () => {
    resetAppHarness();
    let fpVersion = 1;
    imageListMock = () => ({
        threadId: 't-fp', items: [imgItem('fp-img')], nextCursor: null,
        sourceFingerprint: 'fp-v' + fpVersion, writable: true,
    });
    let submitAttempts = 0;
    let finishSubmit;
    imageSlimSubmitMock = () => {
        submitAttempts += 1;
        if (submitAttempts === 1) return Promise.reject('source fingerprint changed 指纹变化');
        return new Promise(resolve => { finishSubmit = resolve; });
    };
    inventoryTasks = [{ threadId: 't-fp', title: '指纹测试项', project: 'demo', projectSource: 'assignment',
        source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 2 }];
    render();
    await tick();
    navigate('任务');
    await tick();
    byAria('图片瘦身预览 t-fp').onClick();
    await tick();
    await tick();
    await submitImageBtn().onClick();
    await tick();
    assert.equal(submitAttempts, 1, '指纹报错后不得自动重试写队列');
    assert.ok(dialog());
    assert.match(html, /预览期间任务分片已变化，请重新加载预览/);
    assert.match(html, /重新预览/);
    assert.equal(submitImageBtn().disabled, true);

    fpVersion = 2;
    buttonExact('重新预览').onClick();
    await tick();
    await tick();
    assert.equal(submitAttempts, 1, '重新预览只读加载不应调用入队');
    assert.equal(submitImageBtn().disabled, false);

    const beforeAutoExec = callArgs('execute_auto_repair_now').length;
    const beforeQueueFetch = callArgs('get_auto_repair_queue').length;
    submitImageBtn().onClick();
    submitImageBtn().onClick();
    await tick();
    assert.equal(submitAttempts, 2, '提交中重复点击必须防重入');
    finishSubmit({ enqueued: 1, skipped: [] });
    await tick();
    await tick();
    const enqCalls = callArgs('enqueue_image_slim_selection');
    assert.equal(enqCalls.length, 2);
    assert.deepEqual(enqCalls[1], { threadId: 't-fp', sourceFingerprint: 'fp-v2', overrides: [] });
    assert.equal(dialog(), undefined, '入队交付后关闭预览窗口');
    assert.match(html, /仅入队未执行/);
    assert.match(html, /队列与迁移/);
    assert.equal(callArgs('execute_auto_repair_now').length, beforeAutoExec, '入队后不得自动执行');
    assert.ok(callArgs('get_auto_repair_queue').length > beforeQueueFetch, '入队后刷新队列');
});

test('批量图片瘦身预览与行入口同一预览窗且严格单任务可用', async () => {
    resetAppHarness();
    imageListMock = (args) => ({
        threadId: args.threadId, items: [imgItem('one-' + args.threadId)],
        nextCursor: null, sourceFingerprint: 'fp-' + args.threadId, writable: true,
    });
    inventoryTasks = [
        { threadId: 'img-a', title: '图A任务', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 2 },
        { threadId: 'img-b', title: '图B任务', project: 'demo', projectSource: 'assignment',
          source: 'normal', modelProvider: 'openai', cwdExists: true, archived: false, oversizedImages: 2 },
    ];
    render();
    await tick();
    navigate('任务');
    await tick();

    toggle('图A任务');
    toggle('图B任务');
    const multiBtn = buttonExact('图片瘦身预览');
    assert.equal(multiBtn.disabled, true);
    assert.equal(multiBtn.title, '图片瘦身需逐任务预览，请每次只选择 1 个任务');
    multiBtn.onClick();
    render();
    assert.equal(dialog(), undefined);
    assert.doesNotMatch(html, /确认历史图片瘦身/);
    assert.equal(callArgs('list_thread_images').length, 0);

    toggle('图B任务');
    const singleBtn = buttonExact('图片瘦身预览');
    assert.equal(singleBtn.disabled, false);
    singleBtn.onClick();
    await tick();
    assert.match(html, /选择图片瘦身 · 图A任务/);
    assert.equal(callArgs('list_thread_images').at(-1).threadId, 'img-a');
    dialog().props.onCancel();
    render();

    byAria('图片瘦身预览 img-a').onClick();
    await tick();
    assert.match(html, /选择图片瘦身 · 图A任务/);
    assert.equal(callArgs('list_thread_images').at(-1).threadId, 'img-a');
    dialog().props.onCancel();
    render();
    assert.equal(callArgs('enqueue_image_slim').length, 0);
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);
});

async function mountEntryEditor(initialRow, onSaveSpy, extraProps = {}) {
    const EntryModal = loadTsModule(path.join(__dirname, 'components/EntryEditorModal.tsx')).default;
    await renderElement(() => react.createElement(EntryModal, {
        initial: initialRow,
        existingKeys: initialRow.isNew ? [] : [initialRow.key],
        retiredKeys: [],
        onRefreshKeys: () => {},
        onSave: onSaveSpy,
        onClose: () => {},
        ...extraProps,
    }));
    await tick();
}
function blankPoolRow(keyVal, isNew) {
    return {
        key: keyVal, isNew, display_name: keyVal || '', enabled: true, preset: 'generic',
        upstream: 'https://pool.example/v1', models: [],
        web_search: 'note', web_search_note_max: '', multi_image_tool_mode: '',
        image_slim_threshold_mb: '', image_slim_keep_recent: '', strip_encrypted_reasoning: false, balance: null,
    };
}

test('默认单 Key 配置转换兼容、元数据剥离明文且不迁移旧 kimi2', () => {
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const legacy = {
        listen: '127.0.0.1:8788', log_level: 'info', log_file: '', orphan_header: true,
        entries: {
            kimi: { display_name: 'Kimi', enabled: true, upstream: 'https://k.example/v1', models: [], compat: {} },
            kimi2: { display_name: 'Kimi2', enabled: true, upstream: 'https://k2.example/v1', models: [], compat: {} },
        },
    };
    const legacyRows = types.toEntryRows(legacy);
    assert.equal(legacyRows[0].keys, undefined);
    assert.equal(legacyRows[1].keys, undefined);
    assert.deepEqual(types.effectiveEntryKeys(undefined), [{ id: 'default', label: '默认 Key', enabled: true, priority: 0 }]);
    const legacySaved = types.toConfig(legacyRows, legacy);
    assert.equal('keys' in legacySaved.entries.kimi, false);
    assert.equal(legacySaved.entries.kimi.upstream, legacy.entries.kimi.upstream);
    assert.equal(legacySaved.entries.kimi.display_name, legacy.entries.kimi.display_name);
    assert.equal(types.nextKeyPoolId(['default']), 'key-2');
    assert.equal(types.nextKeyPoolId(['default', 'key-2']), 'key-3');

    const poisoned = {
        ...legacyRows[0],
        keys: [{ id: 'key-2', label: '副号', enabled: true, priority: 2, apiKey: 'sk-SHOULD-NEVER-EXPORT' }],
    };
    const cleanCfg = types.toConfig([poisoned, { ...legacyRows[1], keys: [{ id: 'default', label: '二号主', enabled: true, priority: 0 }] }], legacy);
    assert.deepEqual(cleanCfg.entries.kimi.keys, [{ id: 'key-2', label: '副号', enabled: true, priority: 2 }]);
    assert.deepEqual(cleanCfg.entries.kimi2.keys, [{ id: 'default', label: '二号主', enabled: true, priority: 0 }]);
    assert.ok(!JSON.stringify(cleanCfg).includes('SHOULD-NEVER-EXPORT'));
    assert.equal(cleanCfg.entries.kimi.keys.length, 1);
    assert.equal(cleanCfg.entries.kimi2.keys.length, 1);
    const exported = types.exportRoutesPayload([poisoned]);
    assert.ok(!/api_key|apiKey|SHOULD-NEVER-EXPORT/i.test(exported));
    const imported = types.parseRoutesImport(JSON.stringify({
        kind: 'halcyon-routes', version: 2,
        entries: { kimi: { ...legacy.entries.kimi, keys: [{ id: 'key-2', label: '导入副号', enabled: true, priority: 1, apiKey: 'sk-IMPORT-LEAK' }] } },
    }));
    assert.deepEqual(imported.kimi.keys, [{ id: 'key-2', label: '导入副号', enabled: true, priority: 1 }]);
});

test('新入口未保存禁止写 secret，保存入口后独立 IPC 设密钥且元数据保存不含明文', async () => {
    resetAppHarness();
    const savedCalls = [];
    await mountEntryEditor(blankPoolRow('pool-entry', true), async (row, pendingApiKey) => {
        const cfg = loadTsModule(path.join(__dirname, 'types.ts')).toConfig([row], {});
        savedCalls.push({ row, pendingApiKey, cfg });
        return null;
    });
    assert.match(html, /API Key 池/);
    assert.ok(html.includes('月额度重置优先，5h/周用于调控；活跃会话稳定，空闲30分钟后重选；仅明确配额错误且未输出时切换一次。'));
    assert.match(html, /新入口需先点击底部「保存」/);

    const secretInput = byAria('密钥输入 default', 'input');
    secretInput.onChange({ target: { value: 'sk-new-secret-1111' } });
    render();
    byAria('设置 Key default', 'button').onClick();
    await tick();
    assert.equal(callArgs('set_entry_api_key').length, 0, '新入口未保存绝不能写 secret');
    assert.equal(callArgs('save_config').length, 0);
    assert.match(html, /请先保存入口/);

    buttonExact('+ 添加 Key').onClick();
    render();
    buttonExact('+ 添加 Key').onClick();
    render();
    assert.ok(nodes.find(e => e.props && e.props['data-key-id'] === 'key-2'));
    assert.ok(nodes.find(e => e.props && e.props['data-key-id'] === 'key-3'));
    byAria('备注名 key-2', 'input').onChange({ target: { value: '主备二号' } });
    byAria('优先级 key-2', 'input').onChange({ target: { value: 5 } });
    render();

    await buttonExact('保存').onClick();
    await tick();
    assert.equal(savedCalls.length, 1);
    assert.equal(savedCalls[0].pendingApiKey, '', '底部保存入口不应携带密钥明文参数');
    assert.equal(savedCalls[0].row.keys.length, 3);
    assert.deepEqual(savedCalls[0].row.keys[1], { id: 'key-2', label: '主备二号', enabled: true, priority: 5 });
    assert.ok(!JSON.stringify(savedCalls[0].cfg).includes('sk-new-secret-1111'));
    assert.equal(callArgs('set_entry_api_key').length, 0, '底部保存不自动写入密码草稿');
    assert.match(html, /入口已保存|已保存，现在可设置/);

    byAria('密钥输入 key-2', 'input').onChange({ target: { value: 'sk-key-two-2222' } });
    render();
    await byAria('设置 Key key-2', 'button').onClick();
    await tick();
    await tick();
    assert.deepEqual(callArgs('set_entry_api_key'), [{ entryKey: 'pool-entry', keyId: 'key-2', apiKey: 'sk-key-two-2222' }]);
    assert.equal(callArgs('save_config').length, 0, '设置密钥只走独立 IPC 不调 save_config');
    assert.equal(savedCalls.length, 1, '设置密钥不改入口配置保存次数');
    assert.match(html, /\*\*\*2222/);
    assert.doesNotMatch(html, /sk-key-two-2222/, '界面不回显明文');
});

test('删除 Key 走独立 IPC，删除失败显示错误且不移除元数据行', async () => {
    resetAppHarness();
    secretPoolStore = { 'pool-entry::key-2': '***9999', 'pool-entry::default': '***1111' };
    const initial = {
        ...blankPoolRow('pool-entry', false),
        keys: [
            { id: 'default', label: '默认 Key', enabled: true, priority: 0 },
            { id: 'key-2', label: '备用二号', enabled: true, priority: 1 },
        ],
    };
    const savedCalls = [];
    await mountEntryEditor(initial, async (row, pending) => { savedCalls.push({ row, pending }); return null; });
    assert.match(html, /\*\*\*9999/);
    assert.deepEqual(callArgs('get_entry_key_statuses')[0], { entryKey: 'pool-entry' });

    deleteKeyFailIds.add('key-2');
    await byAria('删除 Key key-2', 'button').onClick();
    await tick();
    assert.deepEqual(callArgs('delete_entry_api_key'), [{ entryKey: 'pool-entry', keyId: 'key-2' }]);
    assert.ok(nodes.find(e => e.props && e.props['data-key-id'] === 'key-2'), '删除失败元数据行必须保留');
    assert.match(html, /删除 Key.*失败/);
    assert.equal(savedCalls.length, 0);

    deleteKeyFailIds.delete('key-2');
    await byAria('删除 Key key-2', 'button').onClick();
    await tick();
    assert.equal(callArgs('delete_entry_api_key').length, 2);
    assert.equal(nodes.find(e => e.props && e.props['data-key-id'] === 'key-2'), undefined, '删除成功后移除行');
    assert.equal(savedCalls.length, 0, '删除密钥本身不调 onSave/save_config');

    await buttonExact('保存').onClick();
    await tick();
    assert.equal(savedCalls.length, 1);
    assert.deepEqual(savedCalls[0].row.keys.map(k => k.id), ['default']);
    assert.equal(savedCalls[0].pending, '');
});

test('多 Key 用量分组独立展示不汇总、cooldown/未知状态与单 Key 回归', async () => {
    resetAppHarness();
    const UsagePage = loadTsModule(path.join(__dirname, 'pages/UsagePage.tsx')).default;
    const now = Date.now();
    const mkRow = (label, pct) => ({ label, pct, reset: null, reset_at_ms: now + 3600_000, detail: null, text: '' });
    const refreshed = [];
    const balances = [
        {
            name: 'multi-e', display_name: '多 Key 入口', preset: 'kimi', has_key: true,
            status: 'ok', fetched_at_ms: now,
            rows: [{ label: '不应出现的汇总窗口', pct: 99, reset: null, reset_at_ms: null, detail: null, text: '' }],
            keys: [
                { keyId: 'default', label: '主号 A', enabled: true, priority: 0, configured: true,
                  masked: 'sk-...a111', rows: [mkRow('5小时', 20), mkRow('月额度', 40)], status: 'ok', fetchedAtMs: now - 60_000 },
                { keyId: 'key-2', label: '备用 B', enabled: false, priority: 1, configured: true,
                  masked: 'sk-...b222', rows: [mkRow('5小时', 70)], status: 'ok', cooldownUntilMs: now + 120_000 },
                { keyId: 'key-3', label: '未知用量 C', enabled: true, priority: 2, configured: true,
                  masked: 'sk-...c333', rows: null, status: '未知套餐额度' },
                { keyId: 'key-4', label: '未配置 D', enabled: true, priority: 3, configured: false,
                  masked: null, rows: null, status: '未配置 API Key' },
            ],
        },
        {
            name: 'single-e', display_name: '单 Key 入口', preset: 'glm', has_key: true,
            status: 'ok', rows: [mkRow('周额度', 33)],
        },
    ];
    await renderElement(() => react.createElement(UsagePage, {
        status: null, balances, entryOrder: ['multi-e', 'single-e'], usageDisplay: 'used',
        onChangeDisplay: () => {}, onRefreshAll: () => {},
        onRefreshEntry: async (key) => { refreshed.push(key); }, onGoSettings: () => {},
    }));
    await tick();
    const groups = nodes.filter(e => e.props && e.props.className === 'usage-key-group');
    assert.equal(groups.length, 4);
    const groupHtml = (keyId) => ssr(groups.find(g => g.props['data-key-id'] === keyId));
    const gA = groupHtml('default');
    assert.match(gA, /主号 A/);
    assert.match(gA, /20%/);
    assert.match(gA, /40%/);
    assert.match(gA, /sk-\.\.\.a111/);
    assert.match(gA, /启用/);
    assert.ok(gA.indexOf('5小时') !== gA.lastIndexOf('月额度'), '不同窗口分行展示');
    const gB = groupHtml('key-2');
    assert.match(gB, /备用 B/);
    assert.match(gB, /已停用/);
    assert.match(gB, /冷却中/);
    assert.match(gB, /70%/);
    assert.doesNotMatch(gB, /20%|40%/);
    assert.match(groupHtml('key-3'), /未知套餐额度/);
    assert.match(groupHtml('key-4'), /未配置/);
    assert.doesNotMatch(html, /不应出现的汇总窗口/, '多 Key 不把外层或彼此额度加成展示');
    assert.match(html, /周额度/);
    assert.match(html, /33%/);
    const refreshBtns = nodes.filter(e => e.type === 'button' && e.props.children === '刷新');
    await refreshBtns[0].props.onClick();
    await tick();
    assert.deepEqual(refreshed, ['multi-e']);
});

test('提供商/模型诊断 chip 新文案与回退、无 chip 场景及修复语义不回归', async () => {
    resetAppHarness();
    const base = {
        project: 'demo', projectSource: 'assignment', cwdExists: true, archived: false, source: 'normal',
        modelProvider: 'openai', modelMismatch: null, providerMismatch: null,
        staleRootsCount: 0, lineageBreaksCount: 0, oversizedImages: 0,
        hasComplexCheckpoint: false, isParentOfOthers: false,
    };
    inventoryTasks = [
        { ...base, threadId: 'p-missing', title: '缺失提供商项', providerMismatch: 'gone-p', providerIssueKind: 'missing', modelMismatch: 'also-bad' },
        { ...base, threadId: 'p-unavail', title: '失效提供商项', providerMismatch: 'p2', providerIssueKind: 'unavailable' },
        { ...base, threadId: 'p-undef', title: '缺省类型项', providerMismatch: 'p3' },
        { ...base, threadId: 'p-null', title: '空类型项', providerMismatch: 'p4', providerIssueKind: null },
        { ...base, threadId: 'm-only', title: '纯模型失效项', modelMismatch: 'old-m' },
        { ...base, threadId: 'halcyon-ok', title: '合法Halcyon项', modelProvider: 'halcyon' },
    ];
    tasks = [task('m-only', { modelMismatch: 'old-m' })];
    render();
    await tick();
    navigate('任务');
    await tick();
    await button('深度诊断').onClick();
    await tick();
    const rowHtml = (title) => {
        const row = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' &&
            e.props.className.split(' ')[0] === 'tc-row' && ssr(e).includes(title));
        assert.ok(row, 'missing row ' + title);
        return ssr(row);
    };
    const miss = rowHtml('缺失提供商项');
    assert.match(miss, /tc-row tc-row-critical/);
    assert.match(miss, /chip error-chip">提供商不存在</);
    assert.doesNotMatch(miss, /模型失效|提供商失效</);
    assert.match(rowHtml('失效提供商项'), /chip error-chip">提供商失效</);
    assert.doesNotMatch(rowHtml('失效提供商项'), /提供商不存在/);
    assert.match(rowHtml('缺省类型项'), /chip error-chip">提供商失效</);
    assert.match(rowHtml('空类型项'), /chip error-chip">提供商失效</);

    const modelRow = rowHtml('纯模型失效项');
    assert.match(modelRow, /chip error-chip">模型失效</);
    assert.doesNotMatch(modelRow, /提供商失效|提供商不存在/);
    assert.equal(box('纯模型失效项').checked, true);
    assert.equal(box('纯模型失效项').disabled, false);

    const okRow = rowHtml('合法Halcyon项');
    assert.match(okRow.slice(0, 60), /class="tc-row"/);
    assert.doesNotMatch(okRow, /提供商失效|提供商不存在|模型失效/);
    assert.doesNotMatch(html, /提供商不一致|>模型不匹配</);
    assert.equal(button('修复所选 (1)').disabled, false);
    await button('修复所选 (1)').onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_unified_repairs').at(-1), { threadIds: ['m-only'] });
    const Drawer = loadTsModule(path.join(__dirname, 'components/TaskDetailDrawer.tsx')).default;
    const drawerHtml = ssr(react.createElement(Drawer, {
        detail: {
            summary: {
                threadId: 'drawer-m', title: '抽屉项', project: 'demo', projectSource: 'assignment',
                cwd: null, cwdExists: true, modelProvider: 'openai', model: 'old-m', reasoningEffort: null,
                source: 'normal', archived: false, createdAt: null, updatedAt: null, rolloutPath: null,
                shardFormat: '.jsonl', shardCount: 1, totalBytes: 10, hasComplexCheckpoint: false,
                providerMismatch: null, modelMismatch: 'old-m', canMigrate: true, migrateBlockReason: null,
                staleRootsCount: 0, lineageBreaksCount: 0, oversizedImages: 0, isParentOfOthers: false,
            },
            shardFiles: [], staleRoots: [], lineageBreaks: [], replayError: null,
        },
        loading: false, error: null, codexRunning: false, actionBusy: false,
        onClose: () => {}, onScanSingle: () => {}, onPreviewSingle: () => {},
        onOpenChangeProvider: () => {}, onRename: async () => {}, onArchiveToggle: async () => {},
        onOpenFolder: async () => {}, onRequestDelete: () => {},
    }));
    assert.match(drawerHtml, /模型失效/);
    assert.doesNotMatch(drawerHtml, /模型不匹配/);
});
test('S1 切换目标提供商拉取失败不残留旧候选或缺Key提示，错误候选不可提交', async () => {
    resetAppHarness();
    migrationOptionsMock = async ({ targetProvider }) => {
        if (targetProvider === 'openai') {
            return {
                targetProvider: 'openai', defaultModel: 'gpt-a', candidateModels: ['gpt-a'],
                missingKeyWarning: 'openai-缺Key提示', sourceNote: 'openai-来源说明',
            };
        }
        throw '目标提供商无可用 Key';
    };
    const Modal = loadTsModule(path.join(__dirname, 'components/ChangeProviderModal.tsx')).default;
    let closeCount = 0;
    const results = [];
    await renderElement(() => react.createElement(Modal, {
        tasks: [{ threadId: 't-reg', title: '普通任务', source: 'normal', modelProvider: 'custom' }],
        registeredProviders: [
            { id: 'openai', name: 'OpenAI', isActive: true },
            { id: 'halcyon', name: 'Codex Switch', isActive: false },
        ],
        defaultProvider: 'openai', codexRunning: false,
        onClose: () => { closeCount += 1; },
        onSuccess: (report, tp) => { results.push({ report, tp }); },
    }));
    await tick();
    await tick();
    assert.equal(byAria('目标模型', 'select').value, 'gpt-a');
    assert.match(html, /openai-缺Key提示/);
    assert.match(html, /openai-来源说明/);

    const targetRadio = (id) => nodes.find(e => e.type === 'input' && e.props.type === 'radio' && e.props.value === id).props;
    targetRadio('halcyon').onChange();
    render();
    await tick();
    await tick();

    assert.equal(callArgs('enqueue_provider_change').length, 0);
    assert.doesNotMatch(html, /gpt-a/);
    assert.doesNotMatch(html, /openai-缺Key提示/);
    assert.doesNotMatch(html, /openai-来源说明/);
    assert.match(html, /目标提供商无可用 Key/);
    assert.equal(byAria('目标模型', 'input').value, '');
    const submitBtn = button('确认入队');
    assert.equal(submitBtn.disabled, true);
    await submitBtn.onClick();
    await tick();
    assert.equal(callArgs('enqueue_provider_change').length, 0);
    assert.equal(results.length, 0);

    // 非提交中仍可正常关闭
    buttonExact('关闭').onClick();
    assert.equal(closeCount, 1);
});

test('S1 两批提交中禁用顶部关闭与 Esc 取消且不在关窗后继续，未提交关闭不受影响', async () => {
    resetAppHarness();
    migrationOptionsMock = async ({ targetProvider }) => ({
        targetProvider, defaultModel: 'model-x', candidateModels: ['model-x'], missingKeyWarning: null, sourceNote: '',
    });
    const Modal = loadTsModule(path.join(__dirname, 'components/ChangeProviderModal.tsx')).default;
    let releaseRegular;
    const regularGate = new Promise(r => { releaseRegular = r; });
    let enqueueCall = 0;
    enqueueProviderChangeMock = async ({ threadIds }) => {
        enqueueCall += 1;
        if (enqueueCall === 1) await regularGate;
        return { enqueued: threadIds.length, skipped: [] };
    };
    let closeCount = 0;
    const results = [];
    const mount = () => renderElement(() => react.createElement(Modal, {
        tasks: [
            { threadId: 'r-1', title: '普通', source: 'normal' },
            { threadId: 's-1', title: '子代理', source: 'subagent' },
        ],
        registeredProviders: [{ id: 'openai', name: 'OpenAI', isActive: true }],
        defaultProvider: 'openai', codexRunning: false,
        onClose: () => { closeCount += 1; },
        onSuccess: (report, tp) => { results.push({ report, tp }); },
    }));
    await mount();
    await tick();
    await tick();

    // 未提交时 Esc 取消正常关闭
    let preventedIdle = false;
    dialog().props.onCancel({ preventDefault: () => { preventedIdle = true; } });
    assert.equal(preventedIdle, false);
    assert.equal(closeCount, 1);
    closeCount = 0;

    await mount();
    await tick();
    await tick();
    byAria('单独确认子代理风险', 'input').onChange({ target: { checked: true } });
    render();
    const startClick = button('按顺序入队').onClick;
    void startClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_provider_change').map(c => c.threadIds), [['r-1']]);

    assert.equal(buttonExact('取消').disabled, true);
    assert.equal(buttonExact('关闭').disabled, true);
    // 即便程序化触发关闭回调或 Esc，也必须被守卫拦截
    buttonExact('关闭').onClick();
    let preventedBusy = false;
    dialog().props.onCancel({ preventDefault: () => { preventedBusy = true; } });
    assert.equal(preventedBusy, true);
    assert.equal(closeCount, 0);

    releaseRegular();
    for (let i = 0; i < 5; i += 1) await tick();
    assert.deepEqual(callArgs('enqueue_provider_change').map(c => c.threadIds), [['r-1'], ['s-1']]);
    assert.equal(closeCount, 0);
    assert.equal(results.length, 1);
    assert.equal(results[0].report.enqueued, 2);
});
test('S2 panel-hidden 立即使迟到深扫失效、不复活结果且复位 busy', async () => {
    resetAppHarness();
    inventoryTasks = [{ threadId: 'scan-a', title: '任务A', project: 'demo', projectSource: 'assignment', cwdExists: true, source: 'normal' }];
    let resolveScan;
    unifiedScanMock = () => new Promise(r => { resolveScan = r; });
    render();
    await tick();
    navigate('任务');
    await tick();

    buttonExact('深度诊断').onClick();
    await tick();
    assert.match(html, /诊断中…/);

    events['panel-hidden']?.();
    await tick();
    assert.doesNotMatch(html, /上次深度诊断/);
    assert.equal(buttonExact('深度诊断').disabled, false, 'panel-hidden 后不应卡在诊断中');

    resolveScan({
        default_model: 'selected-model', default_provider: 'openai',
        tasks: [task('scan-a', { modelMismatch: 'old-m' })],
    });
    await tick();
    await tick();
    assert.doesNotMatch(html, /上次深度诊断/);
    assert.doesNotMatch(html, /模型失效/);
    assert.equal(buttonExact('深度诊断').disabled, false);
});

test('S2 隐藏后发起新单行扫描，旧全量迟到不覆盖新结果也不提前清 busy', async () => {
    resetAppHarness();
    inventoryTasks = [{ threadId: 'scan-a', title: '任务A', project: 'demo', projectSource: 'assignment', cwdExists: true, source: 'normal' }];
    const pending = [];
    unifiedScanMock = (args) => new Promise(r => { pending.push({ args, resolve: r }); });
    render();
    await tick();
    navigate('任务');
    await tick();

    buttonExact('深度诊断').onClick();
    await tick();
    assert.equal(pending.length, 1);
    assert.equal(pending[0].args.input, null);

    events['panel-hidden']?.();
    await tick();
    byAria('诊断任务 scan-a').onClick();
    await tick();
    assert.equal(pending.length, 2);
    assert.deepEqual(pending[1].args, { input: 'scan-a', includeArchived: false });
    assert.match(html, /诊断中…/);

    pending[0].resolve({
        default_model: 'selected-model', default_provider: 'openai',
        tasks: [task('old-full', { modelMismatch: 'old-m' })],
    });
    await tick();
    await tick();
    assert.doesNotMatch(html, /old-full/);
    assert.doesNotMatch(html, /上次深度诊断/);
    assert.match(html, /诊断中…/, '旧扫描 finally 不得提前结束新扫描 busy');

    pending[1].resolve({
        default_model: 'selected-model', default_provider: 'openai',
        tasks: [task('scan-a', { modelMismatch: 'single-m' })],
    });
    await tick();
    await tick();
    assert.match(html, /上次深度诊断/);
    assert.match(html, /模型失效/);
    assert.match(html, /当前筛选：独立可修复 1 项/);
    assert.doesNotMatch(html, /old-full/);
    assert.equal(buttonExact('深度诊断').disabled, false);
});

test('S2 更新角标由 appInfo 直接派生，有更新/待安装/需手动下载/无更新切换正确', async () => {
    resetAppHarness();
    let info = {
        version: '1.1.0', product: 'Codex Switch', repository: 'weyham/cx-switch', update_source: 'cdn',
        update_status: '最新', update_note: '', available_version: null,
    };
    appInfoMock = async () => info;
    render();
    await tick();
    await tick();
    const settingsBtn = () => nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props;
    const dot = () => nodes.some(e => e.props?.className === 'nav-dot side-settings-dot');

    assert.equal(settingsBtn().title, '打开设置');
    assert.equal(dot(), false);

    for (const [status, version, expectedTitle, expectedDot] of [
        ['有更新', '1.2.0', '有更新 1.2.0 可用', true],
        ['待安装', '1.2.0', '有更新 1.2.0 已就绪，可安装', true],
        ['需手动下载', '1.2.0', '有更新 1.2.0 可用', true],
        ['最新', null, '打开设置', false],
    ]) {
        info = { ...info, update_status: status, available_version: version };
        events['update-availability']?.();
        await tick();
        await tick();
        assert.equal(settingsBtn().title, expectedTitle, status);
        assert.equal(dot(), expectedDot, status);
    }
});
function s3Summary(id, title) {
    return {
        threadId: id, title, project: 'demo', projectSource: 'assignment',
        cwd: 'C:\\Work', cwdExists: true, modelProvider: 'openai', model: 'm1', reasoningEffort: 'high',
        source: 'normal', archived: false, createdAt: null, updatedAt: null, rolloutPath: null,
        shardFormat: '.jsonl', shardCount: 1, totalBytes: 100, hasComplexCheckpoint: false,
        providerMismatch: null, modelMismatch: null, canMigrate: true, migrateBlockReason: null,
        staleRootsCount: 0, lineageBreaksCount: 0, oversizedImages: 0, isParentOfOthers: false,
    };
}
function s3Detail(id, title) {
    return { summary: s3Summary(id, title), shardFiles: [], staleRoots: [], lineageBreaks: [], replayError: null };
}
function findInTree(el, pred) {
    if (!el || typeof el !== 'object') return null;
    if (pred(el)) return el;
    for (const c of [].concat(el.props?.children ?? [])) {
        const hit = findInTree(c, pred);
        if (hit) return hit;
    }
    return null;
}
const drawerRoot = () => nodes.find(e => e.type === 'aside' && e.props['aria-label'] === '任务详情');
const drawerHtml = () => (drawerRoot() ? ssr(drawerRoot()) : '');
function drawerBtn(text) {
    const root = drawerRoot();
    assert.ok(root, 'drawer should exist');
    const btn = findInTree(root, e => e.type === 'button' && [].concat(e.props.children).join('') === text);
    assert.ok(btn, 'drawer button ' + text);
    return btn.props;
}
function rowDetailBtn(tid) {
    const rows = nodes.filter(e => e.type === 'div' && typeof e.props.className === 'string' && e.props.className.split(' ').includes('tc-row'));
    const row = rows.find(r => findInTree(r, e => e.type === 'button' && e.props['aria-label'] === '诊断任务 ' + tid));
    assert.ok(row, 'row for ' + tid);
    const btn = findInTree(row, e => e.type === 'button' && e.props.children === '详情');
    assert.ok(btn, 'detail button for ' + tid);
    return btn.props;
}

test('S3 详情抽屉 A→B 快速切换慢返回 A 不覆盖 B，抽屉操作只作用于 B', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: false };
    inventoryTasks = [s3Summary('thread-a', '任务甲-A'), s3Summary('thread-b', '任务乙-B')];
    const pending = {};
    taskDetailMock = ({ threadId }) => new Promise((resolve, reject) => {
        (pending[threadId] ??= []).push({ resolve, reject });
    });
    render();
    await tick();
    navigate('任务');
    await tick();

    rowDetailBtn('thread-a').onClick();
    await tick();
    rowDetailBtn('thread-b').onClick();
    await tick();
    assert.deepEqual(callArgs('get_codex_task_detail').map(c => c.threadId), ['thread-a', 'thread-b']);

    pending['thread-b'].shift().resolve(s3Detail('thread-b', '任务乙-B'));
    await tick();
    await tick();
    assert.match(drawerHtml(), /任务乙-B/);

    pending['thread-a'].shift().resolve(s3Detail('thread-a', '任务甲-A'));
    await tick();
    await tick();
    assert.ok(drawerRoot());
    assert.match(drawerHtml(), /任务乙-B/);
    assert.doesNotMatch(drawerHtml(), /任务甲-A/);
    assert.match(drawerHtml(), /<code>thread-b<\/code>/);

    drawerBtn('归档').onClick();
    await tick();
    await tick();
    const manageCalls = callArgs('manage_codex_tasks');
    assert.ok(manageCalls.length >= 1);
    assert.equal(manageCalls.at(-1).action, 'archive');
    assert.deepEqual(manageCalls.at(-1).threadIds, ['thread-b']);
    if (pending['thread-b']?.length) {
        pending['thread-b'].shift().resolve(s3Detail('thread-b', '任务乙-B'));
        await tick();
        await tick();
    }

    drawerBtn('诊断此任务').onClick();
    await tick();
    await tick();
    assert.deepEqual(callArgs('scan_unified').at(-1), { input: 'thread-b', includeArchived: false });
});

test('S3 详情抽屉迟到错误不覆盖当前任务，关闭与 panel-hidden 使在途请求失效', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: false };
    inventoryTasks = [s3Summary('thread-a', '任务甲-A'), s3Summary('thread-b', '任务乙-B')];
    const pending = {};
    taskDetailMock = ({ threadId }) => new Promise((resolve, reject) => {
        (pending[threadId] ??= []).push({ resolve, reject });
    });
    render();
    await tick();
    navigate('任务');
    await tick();

    rowDetailBtn('thread-a').onClick();
    await tick();
    rowDetailBtn('thread-b').onClick();
    await tick();
    pending['thread-b'].shift().resolve(s3Detail('thread-b', '任务乙-B'));
    await tick();
    pending['thread-a'].shift().reject('stale-error-A');
    await tick();
    await tick();
    assert.doesNotMatch(drawerHtml(), /stale-error-A/);
    assert.match(drawerHtml(), /任务乙-B/);

    drawerBtn('关闭').onClick();
    render();
    assert.equal(drawerRoot(), undefined);

    rowDetailBtn('thread-a').onClick();
    await tick();
    assert.ok(drawerRoot());
    assert.ok(pending['thread-a'].length === 1);
    events['panel-hidden']?.();
    await tick();
    await tick();
    assert.equal(drawerRoot(), undefined);
    pending['thread-a'].shift().resolve(s3Detail('thread-a', '任务甲-A'));
    await tick();
    await tick();
    assert.equal(drawerRoot(), undefined);
});
test('S5 normalizeModelReasoning 保留未声明支持集时的合法显式默认档且 toConfig 一致', () => {
    const reasoning = loadTsModule(path.join(__dirname, 'reasoning.ts'));
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    assert.equal(typeof reasoning.normalizeModelReasoning, 'function');

    assert.deepEqual(reasoning.normalizeModelReasoning(null, 'low'), {
        supported_reasoning_levels: null, default_reasoning_level: 'low',
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(undefined, 'MAX'), {
        supported_reasoning_levels: null, default_reasoning_level: 'max',
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(null, 'bogus'), {
        supported_reasoning_levels: null, default_reasoning_level: null,
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(null, null), {
        supported_reasoning_levels: null, default_reasoning_level: null,
    });
    assert.deepEqual(reasoning.normalizeModelReasoning([], 'low'), {
        supported_reasoning_levels: null, default_reasoning_level: 'low',
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(['medium', 'high'], 'low'), {
        supported_reasoning_levels: ['medium', 'high'], default_reasoning_level: 'high',
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(['low', 'high'], 'low'), {
        supported_reasoning_levels: ['low', 'high'], default_reasoning_level: 'low',
    });
    assert.deepEqual(reasoning.normalizeModelReasoning(['none'], null), {
        supported_reasoning_levels: ['none'], default_reasoning_level: 'none',
    });

    const base = { listen: '127.0.0.1:8788', log_level: 'info', log_file: '', orphan_header: true, entries: {} };
    const row = {
        ...blankPoolRow('entry-reason', false),
        models: [
            { id: 'm1', context_window: null, supported_reasoning_levels: null, default_reasoning_level: 'low' },
            { id: 'm2', context_window: null, supported_reasoning_levels: ['medium', 'high'], default_reasoning_level: 'low' },
            { id: 'm3', context_window: null, supported_reasoning_levels: null, default_reasoning_level: null },
        ],
    };
    const cfg = types.toConfig([row], base);
    assert.deepEqual(cfg.entries['entry-reason'].models.map(m => ({
        s: m.supported_reasoning_levels, d: m.default_reasoning_level,
    })), [
        { s: null, d: 'low' },
        { s: ['medium', 'high'], d: 'high' },
        { s: null, d: null },
    ]);
});

test('S5 非 default 单 Key 与空 Key 池按池结构展示，用量页与浮窗不误报未配置 Key', async () => {
    resetAppHarness();
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const keyRow = (keyId, label, configured, masked, pct) => ({
        keyId, label, enabled: true, priority: 0, configured, masked,
        rows: pct == null ? null : [{ label: '5h', pct, reset: null, reset_at_ms: null, detail: null, text: '' }],
        status: configured ? 'ok' : '未配置 API Key',
        fetchedAtMs: Date.now(),
    });

    assert.equal(types.hasMultiKeyPool({ keys: undefined }), false);
    assert.equal(types.hasMultiKeyPool({ keys: [keyRow('default', '默认 Key', true, 'sk-...1111', 10)] }), false);
    assert.equal(types.hasMultiKeyPool({ keys: [keyRow('key-2', '副号', true, 'sk-...2222', 42)] }), true);
    assert.equal(types.hasMultiKeyPool({ keys: [] }), true);

    const now = Date.now();
    const soloBal = {
        name: 'solo-pool', display_name: '仅副号入口', preset: 'glm', has_key: false,
        status: '未配置 API Key', fetched_at_ms: now, rows: [],
        keys: [keyRow('key-2', '副号独苗', true, 'sk-...2222', 42)],
    };
    const emptyBal = {
        name: 'empty-pool', display_name: '空池入口', preset: 'glm', has_key: false,
        status: '未配置 API Key', fetched_at_ms: now, rows: [], keys: [],
    };
    const defaultOnlyBal = {
        name: 'default-only', display_name: '旧单 Key 入口', preset: 'glm', has_key: true,
        status: 'ok', fetched_at_ms: now,
        rows: [{ label: '周', pct: 33, reset: null, reset_at_ms: null, detail: null, text: '' }],
        keys: [keyRow('default', '默认 Key', true, 'sk-...1111', 33)],
    };
    const allBalances = [soloBal, emptyBal, defaultOnlyBal];

    const UsagePage = loadTsModule(path.join(__dirname, 'pages/UsagePage.tsx')).default;
    await renderElement(() => react.createElement(UsagePage, {
        status: null, balances: allBalances, entryOrder: allBalances.map(b => b.name), usageDisplay: 'used',
        onChangeDisplay: () => {}, onRefreshAll: () => {}, onRefreshEntry: async () => {}, onGoSettings: () => {},
    }));
    await tick();
    const pageCards = nodes.filter(e => e.type === 'section' && e.props.className === 'card usage-entry-card');
    const cardFor = (name) => ssr(pageCards.find(c => ssr(c).includes('entry-key-badge">' + name + '<')));
    const soloHtml = cardFor('solo-pool');
    assert.match(soloHtml, /副号独苗/);
    assert.match(soloHtml, /sk-\.\.\.2222/);
    assert.match(soloHtml, /42%/);
    assert.doesNotMatch(soloHtml, /未配置受控 API Key/);
    const emptyHtml = cardFor('empty-pool');
    assert.match(emptyHtml, /Key 池为空/);
    assert.doesNotMatch(emptyHtml, /未配置受控 API Key/);
    const defaultHtml = cardFor('default-only');
    assert.doesNotMatch(defaultHtml, /usage-key-group/);
    assert.match(defaultHtml, /33%/);

    balancesMock = () => ({ usage_display: 'used', routes: allBalances });
    const prevWindow = globalThis.window;
    globalThis.window = { addEventListener: () => {}, removeEventListener: () => {} };
    try {
        const UsagePopover = loadTsModule(path.join(__dirname, 'UsagePopover.tsx')).default;
        await renderElement(() => react.createElement(UsagePopover));
        await tick();
        await tick();
        const popEntries = nodes.filter(e => e.type === 'div' && e.props.className === 'pop-entry');
        const popFor = (name) => ssr(popEntries.find(e => ssr(e).includes('>' + name + '<') || ssr(e).includes(name + '</span>')));
        const popSolo = popFor('仅副号入口');
        assert.match(popSolo, /副号独苗/);
        assert.match(popSolo, /42%/);
        assert.doesNotMatch(popSolo, /pop-status">未配置 API Key</);
        const popEmpty = popFor('空池入口');
        assert.match(popEmpty, /Key 池为空/);
        assert.doesNotMatch(popEmpty, /pop-status">未配置 API Key</);
        const popDefault = popFor('旧单 Key 入口');
        assert.doesNotMatch(popDefault, /pop-key-block/);
        assert.match(popDefault, /33%/);
    } finally {
        resetAppHarness();
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
    }
});
test('S4 新入口首存立即刷新池状态并通知父级刷新，不吞密钥草稿且保存档复用 S5 纯函数', async () => {
    resetAppHarness();
    secretPoolStore = { 's4-pool::key-2': '***7777' };
    const initial = {
        ...blankPoolRow('s4-pool', true),
        keys: [
            { id: 'default', label: '默认 Key', enabled: true, priority: 0 },
            { id: 'key-2', label: '备用二号', enabled: true, priority: 1 },
        ],
        models: [{ id: 'm-low', context_window: null, supported_reasoning_levels: null, default_reasoning_level: 'low' }],
    };
    let savedRow = null;
    let refreshKeysCount = 0;
    await mountEntryEditor(initial, async (row) => { savedRow = row; return null; }, {
        onRefreshKeys: () => { refreshKeysCount += 1; },
    });

    byAria('密钥输入 default', 'input').onChange({ target: { value: 'sk-draft-8888' } });
    render();
    assert.equal(byAria('密钥输入 default', 'input').value, 'sk-draft-8888');
    const statusCallsBefore = callArgs('get_entry_key_statuses').length;
    assert.equal(statusCallsBefore, 0);

    await buttonExact('保存').onClick();
    await tick();
    await tick();

    assert.ok(savedRow);
    assert.equal(savedRow.models[0].default_reasoning_level, 'low', 'handleSubmit 应复用 normalizeModelReasoning 保留显式 low');
    assert.equal(savedRow.models[0].supported_reasoning_levels, null);
    assert.ok(callArgs('get_entry_key_statuses').some(c => c.entryKey === 's4-pool'), '首存后必须查询池状态');
    assert.ok(refreshKeysCount >= 1, '首存后必须调用 onRefreshKeys');
    assert.equal(byAria('密钥输入 default', 'input').value, 'sk-draft-8888', '未提交密钥草稿不应被首存清空');
    const key2Row = nodes.find(e => e.props && e.props['data-key-id'] === 'key-2');
    assert.ok(key2Row);
    assert.match(ssr(key2Row), /\*\*\*7777/, '首存后池状态应从后端刷新到非 default Key');
});

test('S4 删除密钥 await 返回后基于最新 draft 过滤，不覆盖并发备注修改', async () => {
    resetAppHarness();
    secretPoolStore = { 's4-race::default': '***1111', 's4-race::key-2': '***2222', 's4-race::key-3': '***3333' };
    const initial = {
        ...blankPoolRow('s4-race', false),
        keys: [
            { id: 'default', label: '原默认备注', enabled: true, priority: 0 },
            { id: 'key-2', label: '待删二号', enabled: true, priority: 1 },
            { id: 'key-3', label: '保留三号', enabled: true, priority: 2 },
        ],
    };
    let releaseDelete;
    const gate = new Promise(r => { releaseDelete = r; });
    deleteKeyMock = async ({ entryKey, keyId }) => {
        await gate;
        delete secretPoolStore[entryKey + '::' + keyId];
        return { ok: true };
    };
    await mountEntryEditor(initial, async () => null);

    byAria('删除 Key key-2', 'button').onClick();
    await tick();
    byAria('备注名 default', 'input').onChange({ target: { value: '并发新备注' } });
    render();
    assert.equal(byAria('备注名 default', 'input').value, '并发新备注');

    releaseDelete();
    await tick();
    await tick();

    assert.equal(nodes.find(e => e.props && e.props['data-key-id'] === 'key-2'), undefined, '目标 Key 行应删除');
    assert.equal(byAria('备注名 default', 'input').value, '并发新备注', '并发备注编辑不得被旧 poolList 覆盖');
    assert.ok(nodes.find(e => e.props && e.props['data-key-id'] === 'key-3'));
    assert.equal(byAria('备注名 key-3', 'input').value, '保留三号');
});

test('S4 允许显式空 Key 池保存，最后一行可删除且不阻断保存', async () => {
    resetAppHarness();
    secretPoolStore = { 's4-empty::default': '***1111' };
    const initial = {
        ...blankPoolRow('s4-empty', false),
        keys: [{ id: 'default', label: '默认 Key', enabled: true, priority: 0 }],
    };
    const saved = [];
    let closed = 0;
    await mountEntryEditor(initial, async (row) => { saved.push(row); return null; }, {
        onClose: () => { closed += 1; },
    });

    const delBtn = byAria('删除 Key default', 'button');
    assert.equal(delBtn.disabled, false);
    await delBtn.onClick();
    await tick();
    await tick();
    assert.equal(nodes.find(e => e.props && e.props['data-key-id'] === 'default'), undefined);

    await buttonExact('保存').onClick();
    await tick();
    assert.equal(saved.length, 1);
    assert.deepEqual(saved[0].keys, []);
    assert.equal(closed, 1);
});
function p11Inv(id, title, extra = {}) {
    return {
        threadId: id, title, project: 'demo', projectSource: 'assignment', parentThreadId: null,
        cwd: 'C:\\Work', cwdExists: true, modelProvider: 'openai', model: 'm1', reasoningEffort: null,
        source: 'normal', archived: false, createdAt: null, updatedAt: 1700000000,
        rolloutPath: null, shardFormat: '.jsonl', shardCount: 1, totalBytes: 100,
        hasComplexCheckpoint: false, providerMismatch: null, providerIssueKind: null,
        modelMismatch: null, canMigrate: true, migrateBlockReason: null,
        staleRootsCount: 0, lineageBreaksCount: 0, oversizedImages: 0, isParentOfOthers: false,
        ...extra,
    };
}
function p11Diag(id, title, extra = {}) {
    return task(id, { title, staleRoots: [], lineageBreaks: [], oversizedImages: 0, ...extra });
}
const p11RowByTitle = (title) => {
    const row = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' &&
        e.props.className.split(' ')[0] === 'tc-row' && ssr(e).includes(title));
    assert.ok(row, 'missing row ' + title);
    return ssr(row);
};
const p11GroupHtml = (name) => {
    const g = nodes.find(e => e.props && e.props['aria-label'] === '项目 ' + name);
    assert.ok(g, 'missing group ' + name);
    return ssr(g);
};

test('P1-1 mergeInventoryAndDiag 以 inventory 归属/cwd 为准且保留补充行，applyBatchOutcomesToTasks 按 outcome+kinds 精确清理', () => {
    const merge = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const types = loadTsModule(path.join(__dirname, 'types.ts'));
    const inv = [p11Inv('t-in', '当前标题', { project: null, projectSource: null, cwdExists: null })];
    const diag = [p11Diag('t-in', '旧诊断标题', {
        project: '旧目录项目', projectSource: 'assignment', cwdExists: false,
        modelMismatch: 'old-m', providerMismatch: null,
    }), p11Diag('t-extra', '补充行', { modelMismatch: 'old-m' })];

    const rows = merge.mergeInventoryAndDiag(inv, diag);
    assert.equal(rows.length, 2);
    const inRow = rows.find(r => r.threadId === 't-in');
    assert.equal(inRow.fromInventory, true);
    assert.equal(inRow.project, null, 'inv.project=null 不得回退旧 diag.project');
    assert.equal(inRow.projectSource, null, 'inv.projectSource=null 不得回退旧 diag.projectSource');
    assert.equal(inRow.cwdExists, null, 'inv.cwdExists=null 不得回退旧 diag.cwdExists');
    assert.equal(inRow.title, '当前标题');
    const extraRow = rows.find(r => r.threadId === 't-extra');
    assert.equal(extraRow.fromInventory, false);
    assert.equal(extraRow.modelMismatch, 'old-m');

    // 深扫 tasks=[] 时 inv 旧 modelMismatch 不回退进独立可修复集合
    assert.equal(types.selectableTaskIds([], null).size, 0);

    const t = (id, extra) => p11Diag(id, id, extra);
    const input = [
        t('ok-model', { modelMismatch: 'm', providerMismatch: null }),
        t('ok-mig', { modelMismatch: 'm', providerMismatch: 'old-p' }),
        t('roots-prov', { staleRoots: [{ path: 'x', action: 'Remove' }], providerMismatch: 'p', modelMismatch: undefined }),
        t('img-only', { modelMismatch: 'keep-m', oversizedImages: 3 }),
        t('fail-1', { modelMismatch: 'm-fail' }),
        t('skip-1', { staleRoots: [{ path: 'y', action: 'Remove' }] }),
        t('unexec-1', { lineageBreaks: [{ shard: 'a', parentRef: 'b', reason: 'r' }] }),
        t('unknown-kinds', { modelMismatch: 'm-unknown' }),
    ];
    const items = [
        { threadId: 'ok-model', title: null, project: null, outcome: 'done', details: [], kinds: { model: true } },
        { threadId: 'ok-mig', title: null, project: null, outcome: 'done', details: [], kinds: { migration: true } },
        { threadId: 'roots-prov', title: null, project: null, outcome: 'done', details: [], kinds: { roots: true } },
        { threadId: 'img-only', title: null, project: null, outcome: 'done', details: [], kinds: { images: true } },
        { threadId: 'fail-1', title: null, project: null, outcome: 'failed', details: ['err'], kinds: { model: true } },
        { threadId: 'skip-1', title: null, project: null, outcome: 'skipped', details: ['skip'], kinds: { roots: true } },
        { threadId: 'unknown-kinds', title: null, project: null, outcome: 'done', details: [] },
        { threadId: 'extra-only', title: null, project: null, outcome: 'skipped', phase: 'enqueue', details: ['入队跳过'], kinds: { model: true } },
    ];
    // 故意传入与事件相反的第三参数 Map：正确实现不得再读队列 Map（item.kinds 缺失项除外走保守回退）
    const conflictingQueueMap = new Map([
        ['ok-model', { images: true }],
        ['ok-mig', { model: true }],
        ['roots-prov', { model: true }],
        ['img-only', { model: true }],
        ['unknown-kinds', { model: true }],
    ]);
    const next = merge.applyBatchOutcomesToTasks(input, items, conflictingQueueMap);
    assert.equal(next.length, input.length, '不得删除任务导致补充行丢失');
    const byId = Object.fromEntries(next.map(x => [x.threadId, x]));
    assert.equal(byId['ok-model'].modelMismatch, undefined);
    assert.equal(byId['ok-mig'].providerMismatch, undefined);
    assert.equal(byId['roots-prov'].staleRoots.length, 0);
    assert.equal(byId['roots-prov'].providerMismatch, 'p', '仅修 roots 成功不得清掉 providerMismatch');
    assert.equal(byId['img-only'].modelMismatch, 'keep-m', '仅图片瘦身成功不得清掉模型故障');
    assert.equal(byId['fail-1'].modelMismatch, 'm-fail');
    assert.equal(byId['skip-1'].staleRoots.length, 1);
    assert.equal(byId['unexec-1'].lineageBreaks.length, 1);
    assert.equal(byId['unknown-kinds'].modelMismatch, 'm-unknown', '未知 kinds 保守保留诊断');

    const selectable = types.selectableTaskIds(next, null);
    assert.equal(selectable.has('ok-model'), false);
    assert.equal(selectable.has('ok-mig'), false);
    assert.equal(selectable.has('roots-prov'), false);
    assert.equal(selectable.has('img-only'), true, '图片瘦身成功不影响原有模型故障的可修复资格');
    assert.equal(selectable.has('fail-1'), true);
    assert.equal(selectable.has('skip-1'), true);
    assert.equal(selectable.has('unexec-1'), true);
});

test('P1-1 批次完成后成功项旧故障 chip 消除且不可重复入队修复，失败/跳过/未执行与补充行保留', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: true, executing: false };
    inventoryTasks = [
        p11Inv('ok-m', '修好模型项', { modelMismatch: 'old-m' }),
        p11Inv('fail-m', '失败模型项', { modelMismatch: 'old-m' }),
        p11Inv('skip-roots', '跳过目录项', { staleRootsCount: 1 }),
        p11Inv('keep-unexec', '未执行模型项', { modelMismatch: 'old-m' }),
    ];
    tasks = [
        p11Diag('ok-m', '修好模型项', { modelMismatch: 'old-m' }),
        p11Diag('fail-m', '失败模型项', { modelMismatch: 'old-m' }),
        p11Diag('skip-roots', '跳过目录项', { staleRoots: [{ path: 'x', action: 'Remove' }] }),
        p11Diag('keep-unexec', '未执行模型项', { modelMismatch: 'old-m' }),
        p11Diag('done-extra', '深扫补充修好项', { modelMismatch: 'old-m' }),
        p11Diag('diag-only-extra', '深扫补充未执行项', { modelMismatch: 'old-m' }),
    ];
    render();
    await tick();
    navigate('任务');
    await tick();
    await scan();
    assert.match(html, /当前筛选：独立可修复 6 项/);
    assert.match(p11RowByTitle('修好模型项'), /模型失效/);

    const k = (extra) => ({ model: false, roots: false, lineage: false, migration: false, images: false, cwd: false, ...extra });
    // 队列 Map 故意给相反 kinds（若代码读队列 Map 就会误清/漏清）
    await setQueue([
        { threadId: 'ok-m', status: 'pending', kinds: k({ images: true }) },
        { threadId: 'done-extra', status: 'pending', kinds: k({ images: true }) },
        { threadId: 'fail-m', status: 'pending', kinds: k({ images: true }) },
        { threadId: 'skip-roots', status: 'pending', kinds: k({ images: true }) },
    ], true);
    await tick();
    queue = {
        ...queue,
        queue: {
            targetModel: 'selected-model',
            items: [{ threadId: 'keep-unexec', title: '未执行模型项', status: 'pending', kinds: k({ model: true }) }],
        },
    };

    events['auto-repair-batch-finished']?.({
        payload: {
            done: 2, failed: 1, skipped: 1, remaining: 1, elapsedMs: 120, paused: true,
            items: [
                { threadId: 'ok-m', title: '修好模型项', project: 'demo', outcome: 'done', details: [], kinds: k({ model: true }) },
                { threadId: 'done-extra', title: '深扫补充修好项', project: null, outcome: 'done', details: [], kinds: k({ model: true }) },
                { threadId: 'fail-m', title: '失败模型项', project: 'demo', outcome: 'failed', details: ['boom'], kinds: k({ model: true }) },
                { threadId: 'skip-roots', title: '跳过目录项', project: 'demo', outcome: 'skipped', details: ['complex'], kinds: k({ roots: true }) },
            ],
        },
    });
    await tick();
    await tick();

    assert.doesNotMatch(p11RowByTitle('修好模型项'), /模型失效/, 'done 后旧模型失效 chip 必须消除');
    assert.match(p11RowByTitle('深扫补充修好项'), /深扫补充修好项/);
    assert.doesNotMatch(p11RowByTitle('深扫补充修好项'), /模型失效/, 'fromInventory:false 补充行保留但已清故障');

    assert.match(p11RowByTitle('失败模型项'), /模型失效/);
    assert.match(p11RowByTitle('跳过目录项'), /目录失效/);
    assert.match(p11RowByTitle('未执行模型项'), /模型失效/);
    assert.match(p11RowByTitle('深扫补充未执行项'), /模型失效/);
    assert.match(html, /当前筛选：独立可修复 3 项/);

    // 即便仅对已成功项做管理勾选（排除其他仍在选中的未执行项干扰），也不能再次进入独立修复
    if (box('深扫补充未执行项').checked) {
        box('深扫补充未执行项').onChange();
        render();
    }
    box('修好模型项').onChange();
    render();
    assert.equal(box('修好模型项').checked, true);
    const repairBtn = nodes.find(e => e.type === 'button' && /^(排队)?修复所选/.test([].concat(e.props.children).join('')));
    assert.match([].concat(repairBtn.props.children).join(''), /\(0\)$/);
    assert.equal(repairBtn.props.disabled, true);
    await repairBtn.props.onClick();
    await tick();
    assert.equal(callArgs('enqueue_unified_repairs').length, 0);
});

test('P1-1 列表中 inventory 的 project/projectSource/cwdExists 为 null 时不回退旧 diag 值', async () => {
    resetAppHarness();
    inventoryTasks = [p11Inv('attr-t', '归属测试项', { project: null, projectSource: null, cwdExists: null })];
    tasks = [p11Diag('attr-t', '旧诊断标题', {
        project: '旧项目组', projectSource: 'assignment', cwdExists: false,
    })];
    render();
    await tick();
    navigate('任务');
    await tick();
    await scan();

    assert.ok(p11GroupHtml('未归属项目').includes('归属测试项'), 'project=null 应归入未归属项目组');
    const oldGroup = nodes.find(e => e.props && e.props['aria-label'] === '项目 旧项目组');
    assert.ok(!oldGroup || !ssr(oldGroup).includes('归属测试项'));
    assert.doesNotMatch(p11RowByTitle('归属测试项'), /工作目录不存在/, 'cwdExists=null 不得回退旧 diag false');
});
test('P1-1 图片补口：kinds.images done 后 oversizedImages 回退当前 inventory 而非旧 diag 或武断清零', () => {
    const merge = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const tasks = [
        task('img-t', { oversizedImages: 4 }),
        task('img-fail', { oversizedImages: 4 }),
        task('img-supp', { oversizedImages: 4 }),
    ];
    const next = merge.applyBatchOutcomesToTasks(tasks, [
        { threadId: 'img-t', title: null, project: null, outcome: 'done', details: [], kinds: { images: true } },
        { threadId: 'img-fail', title: null, project: null, outcome: 'failed', details: ['boom'], kinds: { images: true } },
    ], new Map([['img-t', { model: true }]]));

    const inv1 = [p11Inv('img-t', '剩余1图', { oversizedImages: 1 }), p11Inv('img-fail', '图片失败', { oversizedImages: 4 })];
    const rows1 = merge.mergeInventoryAndDiag(inv1, next);
    const r1 = rows1.find(r => r.threadId === 'img-t');
    assert.equal(r1.oversizedImages, 1, 'done 后必须采用新 inventory 剩余 1，不能保留旧 diag=4 或清零为 0');

    const inv0 = [p11Inv('img-t', '全部瘦身完成', { oversizedImages: 0 }), p11Inv('img-fail', '图片失败', { oversizedImages: 4 })];
    const rows0 = merge.mergeInventoryAndDiag(inv0, next);
    assert.equal(rows0.find(r => r.threadId === 'img-t').oversizedImages, 0, '新 inventory 为 0 时显示 0');
    assert.equal(rows0.find(r => r.threadId === 'img-fail').oversizedImages, 4, '失败项保留旧待处理计数');

    const supp = rows0.find(r => r.threadId === 'img-supp');
    assert.ok(supp, '补充行保留');
    assert.equal(supp.fromInventory, false);
    assert.equal(supp.oversizedImages, 4, 'fromInventory:false 无新 inventory 事实时不得凭空清零');
});

test('P1-1 图片补口集成：图片批次 done 后行 chip 与严重级别随新 inventory 剩余数更新', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: true, executing: false };
    inventoryTasks = [p11Inv('img-ui', '图片瘦身任务', { oversizedImages: 4 })];
    tasks = [p11Diag('img-ui', '图片瘦身任务', { oversizedImages: 4 })];
    render();
    await tick();
    navigate('任务');
    await tick();
    await scan();
    assert.match(p11RowByTitle('图片瘦身任务'), /图片瘦身 ×4/);

    await setQueue([{
        threadId: 'img-ui', status: 'pending',
        kinds: { model: true, roots: false, lineage: false, migration: false, images: false, cwd: false },
    }], true);
    await tick();

    inventoryTasks = [p11Inv('img-ui', '图片瘦身任务', { oversizedImages: 1 })];
    queue = { ...queue, queue: { targetModel: 'selected-model', items: [] } };
    events['auto-repair-batch-finished']?.({
        payload: {
            done: 1, failed: 0, skipped: 0, remaining: 0, elapsedMs: 50, paused: false,
            items: [{ threadId: 'img-ui', title: '图片瘦身任务', project: 'demo', outcome: 'done', details: ['部分图片已瘦身'], kinds: { model: false, roots: false, lineage: false, migration: false, images: true, cwd: false } }],
        },
    });
    await tick();
    await tick();
    await tick();

    assert.match(p11RowByTitle('图片瘦身任务'), /chip warn-chip">图片瘦身 ×1/, '用户保留部分图片后必须显示真实剩余 1');
    assert.doesNotMatch(p11RowByTitle('图片瘦身任务'), /图片瘦身 ×4/);

    inventoryTasks = [p11Inv('img-ui', '图片瘦身任务', { oversizedImages: 0 })];
    events['auto-repair-batch-finished']?.({
        payload: {
            done: 1, failed: 0, skipped: 0, remaining: 0, elapsedMs: 40, paused: false,
            items: [{ threadId: 'img-ui', title: '图片瘦身任务', project: 'demo', outcome: 'done', details: ['剩余图片已处理'], kinds: { model: false, roots: false, lineage: false, migration: false, images: true, cwd: false } }],
        },
    });
    await tick();
    await tick();
    await tick();
    assert.doesNotMatch(p11RowByTitle('图片瘦身任务'), /chip warn-chip">图片瘦身/, '新 inventory 剩余 0 时不再显示图片 chip');
    assert.doesNotMatch(p11RowByTitle('图片瘦身任务'), /tc-row-warning/);
});

test('P2-6 harness 自检：effect deps 变化先清理旧 effect、卸载时清理、reset 卸载清理且卸载后 setState 无效', async () => {
    resetAppHarness();
    const m = mocks.react;
    const log = [];
    let setter;
    function Probe({ v }) {
        const [val, setVal] = m.useState('init');
        setter = setVal;
        m.useEffect(() => {
            log.push('run:' + v);
            return () => log.push('clean:' + v);
        }, [v]);
        return react.createElement('span', null, val + '|' + v);
    }
    function Host({ show, v }) {
        return react.createElement('div', null, show ? react.createElement(Probe, { v }) : react.createElement('i', null, 'empty'));
    }
    let hp = { show: true, v: 1 };
    await renderElement(() => react.createElement(Host, hp));
    assert.deepEqual(log, ['run:1']);

    hp = { show: true, v: 2 };
    render();
    assert.deepEqual(log, ['run:1', 'clean:1', 'run:2'], 'deps 变化必须先执行上一次 cleanup');

    hp = { show: false, v: 2 };
    render();
    assert.deepEqual(log, ['run:1', 'clean:1', 'run:2', 'clean:2'], '组件从树中移除时必须执行卸载 cleanup');
    setter('late-after-unmount');
    render();
    assert.doesNotMatch(html, /late-after-unmount/, '卸载后 setState 不应污染已卸载 fiber');

    hp = { show: true, v: 3 };
    render();
    log.length = 0;
    resetAppHarness();
    assert.deepEqual(log, ['clean:3'], 'resetAppHarness 清空树前必须执行在挂载 effect 的清理');
});

test('P2-6 harness 自检：fiber 身份不跨宿主类型碰撞且前置条件兄弟插拔不丢无 key 兄弟状态', async () => {
    resetAppHarness();
    const m = mocks.react;
    let cellSetter;
    function Cell({ init }) {
        const [val, setVal] = m.useState(init);
        cellSetter = setVal;
        return react.createElement('b', null, val);
    }
    function Hint() {
        return react.createElement('u', null, 'hint');
    }
    function Host({ mode, showHint }) {
        if (mode === 'div') return react.createElement('div', null, react.createElement(Cell, { init: 'A' }));
        if (mode === 'span') return react.createElement('span', null, react.createElement(Cell, { init: 'B' }));
        return react.createElement('div', null, showHint ? [react.createElement(Hint, { key: 'h' })] : [], react.createElement(Cell, { init: 'C' }));
    }

    let hp = { mode: 'div' };
    await renderElement(() => react.createElement(Host, hp));
    cellSetter('edited-A');
    render();
    assert.match(html, /edited-A/);

    hp = { mode: 'span' };
    render();
    assert.match(html, /<span><b>B<\/b><\/span>/, '宿主容器类型从 div 变 span 时子组件应重新挂载为初始 B，不串用 div 下状态');
    assert.doesNotMatch(html, /edited-A/);

    hp = { mode: 'third', showHint: false };
    await renderElement(() => react.createElement(Host, hp));
    cellSetter('keep-me');
    render();
    hp = { mode: 'third', showHint: true };
    render();
    assert.match(html, /keep-me/, '不同组件类型的前置条件兄弟插拔不应导致无 key 组件丢状态');
});

test('P2-6 harness 自检：mocks.react 原地覆盖恢复保持引用不变且缓存子模块同步生效', async () => {
    assert.equal(typeof patchReactHooks, 'function', 'harness 应提供原地覆盖/恢复 hooks 的 patchReactHooks');
    resetAppHarness();
    const beforeRef = mocks.react;
    const origUseState = mocks.react.useState;
    // 触发一个子模块提前进缓存（模拟已缓存组件闭包持有 react 引用）
    const editorPath = path.join(__dirname, 'components/ReasoningLevelsEditor.tsx');
    loadTsModule(editorPath);
    const editorMod = loadTsModule(editorPath);

    let restore;
    try {
        let calls = 0;
        restore = patchReactHooks({
            useState: (init) => { calls += 1; return [typeof init === 'function' ? init() : init, () => {}]; },
        });
        assert.equal(mocks.react, beforeRef, '覆盖期间 mocks.react 对象引用必须保持不变');
        assert.equal(mocks.react.useState('x')[0], 'x');
        // 已缓存模块在渲染时读取同一 react 引用，应同步看到覆盖后的 useState
        const rendered = editorMod.default({ levels: ['low'], defaultLevel: 'low', onChange: () => {} });
        assert.ok(rendered);
        assert.ok(calls > 0, '已缓存子模块应使用同一 mocks.react 上的新 useState');
    } finally {
        if (restore) restore();
    }
    assert.equal(mocks.react, beforeRef, '恢复后引用仍不变');
    assert.equal(mocks.react.useState, origUseState, '恢复后原 useState 精确还原');
    resetAppHarness();
});
test('P2-3 翻页指纹漂移不覆盖基准且禁提交，重新预览后更新基准清空选择可正常入队', async () => {
    resetAppHarness();
    let phase = 'base';
    const p1 = () => [imgItem('img-a', { defaultAction: 'slim' }), imgItem('img-b', { defaultAction: 'slim' })];
    const p2 = () => [imgItem('img-c', { defaultAction: 'slim' })];
    imageListMock = (args) => {
        const isSecond = args.cursor === 'c2';
        const fp = phase === 'reloaded' ? 'fp-new' : (phase === 'drift' ? 'fp-drift' : 'fp-base');
        return {
            threadId: args.threadId,
            items: isSecond ? p2() : p1(),
            nextCursor: isSecond ? null : 'c2',
            sourceFingerprint: fp,
            writable: true,
        };
    };
    const ctx = await mountImageDialog();
    assert.match(html, /第 1 页/);
    assert.match(html, /共选择瘦身 2 \/ 保留 0/);

    // 第 1 页做一项选择修改（产生稀疏 override）
    byAria('保留图片 img-a', 'button').onClick();
    render();
    assert.match(html, /共选择瘦身 1 \/ 保留 1/);
    assert.equal(submitImageBtn().disabled, false);

    phase = 'drift';
    buttonExact('下一步').onClick();
    await tick();
    await tick();
    assert.match(html, /第 2 页/);
    assert.match(html, /预览期间任务分片已变化，请重新加载预览/);
    assert.equal(submitImageBtn().disabled, true, '翻页指纹变化必须禁用提交');

    // 强制触发提交回调也不发入队 IPC、不关闭弹窗
    await submitImageBtn().onClick();
    await tick();
    assert.equal(callArgs('enqueue_image_slim_selection').length, 0);
    assert.equal(ctx.done.length, 0);

    // 翻回第 1 页仍保持拦截，直到显式重新预览（旧页 override 不重新武装）
    buttonExact('上一步').onClick();
    await tick();
    await tick();
    assert.match(html, /第 1 页/);
    assert.equal(submitImageBtn().disabled, true);

    phase = 'reloaded';
    buttonExact('重新预览').onClick();
    await tick();
    await tick();

    assert.match(html, /第 1 页/);
    assert.equal(callArgs('list_thread_images').at(-1).cursor, null);
    assert.doesNotMatch(html, /预览期间任务分片已变化，请重新加载预览/);
    assert.match(html, /共选择瘦身 2 \/ 保留 0/, '重新预览后 choices 已清空恢复后端默认');
    assert.match(html, /data-image-id="img-a" data-action="slim"/);
    assert.equal(submitImageBtn().disabled, false);

    await submitImageBtn().onClick();
    await tick();
    await tick();
    const enq = callArgs('enqueue_image_slim_selection');
    assert.equal(enq.length, 1);
    assert.deepEqual(enq[0], { threadId: 'task-img', sourceFingerprint: 'fp-new', overrides: [] });
    assert.equal(ctx.done.length, 1);
});
test('A deriveTaskSelection 统一动作资格：排队隔离、补充行、D2 与作用域外勾选边界', () => {
    const { deriveTaskSelection } = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const row = (id, extra = {}) => ({
        threadId: id, fromInventory: true, archived: false, cwdExists: true, oversizedImages: 0,
        inv: { source: 'normal' }, ...extra,
    });
    const rows = [
        row('inv-ok', { oversizedImages: 2 }),
        row('inv-queued', { cwdExists: false, oversizedImages: 3 }),
        row('supp-fix', { fromInventory: false, cwdExists: false, oversizedImages: 4 }),
        row('supp-unfix', { fromInventory: false, cwdExists: false }),
        row('cwd-ok', { cwdExists: false }),
        row('cwd-arch', { cwdExists: false, archived: true }),
        row('cwd-guardian', { cwdExists: false, inv: { source: 'guardian_review' } }),
        row('healthy-unselected'),
    ];
    const selectableIds = new Set(['inv-ok', 'inv-queued', 'supp-fix']);
    const queuedIds = new Set(['inv-queued', 'supp-unfix']);
    const selectedIds = ['inv-ok', 'inv-queued', 'supp-fix', 'supp-unfix', 'cwd-ok', 'cwd-arch', 'cwd-guardian', 'outside-id'];

    const s = deriveTaskSelection(rows, selectedIds, selectableIds, queuedIds);
    assert.deepEqual(s.visibleCheckableIds, ['inv-ok', 'inv-queued', 'supp-fix', 'cwd-ok', 'cwd-arch', 'cwd-guardian', 'healthy-unselected']);
    assert.equal(s.visibleCheckableIdSet.size, s.visibleCheckableIds.length);
    assert.equal(s.visibleCheckableKey, s.visibleCheckableIds.join('\n'));
    assert.deepEqual([...s.effectiveSelectedSet].sort(), [
        'cwd-arch', 'cwd-guardian', 'cwd-ok', 'inv-ok', 'inv-queued', 'supp-fix',
    ].sort(), 'supp-unfix 与 outside-id 不可勾选不进入 effectiveSelectedSet');

    assert.deepEqual(s.visibleSelectedRepairIds, ['inv-ok', 'supp-fix']);
    assert.equal(s.visibleRepairableIds.length, 2);
    assert.equal(s.visibleSelectedRepairIds.length, 2);

    assert.deepEqual(s.manageSelectedIds, ['inv-ok', 'inv-queued', 'cwd-ok', 'cwd-arch', 'cwd-guardian']);
    assert.deepEqual(s.changeProviderSelectedIds, ['inv-ok', 'cwd-ok', 'cwd-arch', 'cwd-guardian'], '排队项不可更改提供商，归档管理项按原口径保留');
    assert.deepEqual(s.cwdRepairSelectedIds, ['cwd-ok'], 'D2 仅非排队、非归档、非 guardian 且 cwdExists=false 的盘点任务');
    assert.equal(s.cwdRepairEligible, false, '混入非 D2 选中任务时目录修复不可用');

    assert.equal(s.imagePreviewEligible, false, '非单一图片目标时不允许批量入口');
    assert.equal(s.selectedQueuedCount, 1);
    assert.equal(s.anyCheckedCount, s.effectiveSelectedSet.size);
    assert.equal(s.isAllVisuallyChecked, false);
    assert.equal(s.isIndeterminate, true);

    // 纯 D2 选择时 cwdRepairEligible=true
    const onlyCwd = deriveTaskSelection(rows, ['cwd-ok'], new Set(), new Set());
    assert.equal(onlyCwd.cwdRepairEligible, true);
    assert.deepEqual(onlyCwd.cwdRepairSelectedIds, ['cwd-ok']);

    // 单一图片任务选择时 imagePreviewEligible=true
    const onlyImg = deriveTaskSelection(rows, ['inv-ok'], selectableIds, queuedIds);
    assert.equal(onlyImg.imagePreviewEligible, true);

    // 全部可勾选选中
    const allIds = s.visibleCheckableIds;
    const allSel = deriveTaskSelection(rows, allIds, selectableIds, queuedIds);
    assert.equal(allSel.isAllVisuallyChecked, true);
    assert.equal(allSel.isIndeterminate, false);
});

test('A toggleTaskSelection 单行与项目切换共用作用域并保持一致语义', () => {
    const { toggleTaskSelection } = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const scope = new Set(['a', 'b', 'c']);
    assert.deepEqual(toggleTaskSelection(['a', 'outside'], ['b'], scope), ['a', 'b']);
    assert.deepEqual(toggleTaskSelection(['a', 'outside'], ['a'], scope), []);
    assert.deepEqual(toggleTaskSelection(['b'], ['b', 'c', 'b'], scope), ['b', 'c']);
    assert.deepEqual(toggleTaskSelection(['b', 'c'], ['b', 'c'], scope), []);
    assert.deepEqual(toggleTaskSelection(['a', 'outside'], ['outside'], scope), ['a', 'outside'], '目标均不可勾选时不改动');
});
test('B mergeInventoryAndDiag 仅从 inventory 透传 recentKeyLabel，旧 diag 不回退', () => {
    const merge = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const inv = [
        p11Inv('kb-a', '有Key项', { recentKeyLabel: '主力备注A' }),
        p11Inv('kb-b', '空Key项', { recentKeyLabel: null }),
        p11Inv('kb-c', '缺省Key项'),
    ];
    const diag = [
        p11Diag('kb-a', '有Key项', { recentKeyLabel: '旧诊断KeyA' }),
        p11Diag('kb-b', '空Key项', { recentKeyLabel: '旧诊断KeyB' }),
        p11Diag('kb-c', '缺省Key项', { recentKeyLabel: '旧诊断KeyC' }),
        p11Diag('kb-supp', '纯补充行', { recentKeyLabel: '旧诊断补充Key' }),
    ];
    const rows = merge.mergeInventoryAndDiag(inv, diag);
    assert.equal(rows.find(r => r.threadId === 'kb-a').recentKeyLabel, '主力备注A');
    assert.equal(rows.find(r => r.threadId === 'kb-b').recentKeyLabel, null, 'inv 为 null 时不回退旧 diag');
    assert.equal(rows.find(r => r.threadId === 'kb-c').recentKeyLabel, null, 'inv 为 undefined 时归一为 null 不回退旧 diag');
    assert.equal(rows.find(r => r.threadId === 'kb-supp').recentKeyLabel, null, 'fromInventory:false 补充行不从 diag 取 Key');
});

test('B 任务列表与详情在 provider/model 附近显示最近 Key 备注，null/缺省不渲染且无占位或掩码', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: false };
    const rowA = p11Inv('kb-ui-a', '带Key任务', { recentKeyLabel: '主力备注A', modelProvider: 'openai', model: 'm-alpha' });
    const rowB = p11Inv('kb-ui-b', '无Key任务', { recentKeyLabel: null, modelProvider: 'openai', model: 'm-beta' });
    const rowC = p11Inv('kb-ui-c', '缺省Key任务', { modelProvider: 'openai', model: 'm-gamma' });
    inventoryTasks = [rowA, rowB, rowC];
    taskDetailMock = async ({ threadId }) => ({
        summary: inventoryTasks.find(t => t.threadId === threadId),
        shardFiles: [], staleRoots: [], lineageBreaks: [], replayError: null,
    });
    render();
    await tick();
    navigate('任务');
    await tick();

    const visibleText = (h) => h.replace(/<[^>]+>/g, ' ');
    const htmlA = p11RowByTitle('带Key任务');
    assert.match(htmlA, /recent-key-chip[^>]*>主力备注A</, 'chip 内只渲染 label 文本本身');
    assert.ok(htmlA.indexOf('m-alpha') < htmlA.indexOf('主力备注A'), 'Key 备注显示在模型附近（其后）');
    assert.doesNotMatch(visibleText(htmlA), /未知 Key|keyId|sk-/);
    for (const title of ['无Key任务', '缺省Key任务']) {
        const h = p11RowByTitle(title);
        assert.doesNotMatch(h, /recent-key-chip/);
        assert.doesNotMatch(visibleText(h), /未知 Key/);
    }

    rowDetailBtn('kb-ui-a').onClick();
    await tick();
    await tick();
    const drawerA = drawerHtml();
    assert.match(drawerA, /<dd class="recent-key-value">主力备注A<\/dd>/, '详情 Key 值仅包含 label');
    assert.match(drawerA, /最近使用 Key/);
    assert.ok(drawerA.indexOf('m-alpha') < drawerA.indexOf('主力备注A'));
    assert.doesNotMatch(visibleText(drawerA), /未知 Key|keyId|sk-/);

    drawerBtn('关闭').onClick();
    render();
    rowDetailBtn('kb-ui-b').onClick();
    await tick();
    await tick();
    const drawerB = drawerHtml();
    assert.ok(drawerB.length > 0);
    assert.doesNotMatch(drawerB, /recent-key-value/);
    assert.doesNotMatch(visibleText(drawerB), /最近使用 Key|未知 Key/);
});
test('H applyBatchOutcomesToTasks 缺 item.kinds 的旧事件走保守不清理回退，失败/跳过即使带 kinds 也不清', () => {
    const merge = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const input = [
        task('legacy-done', { modelMismatch: 'm-old', staleRoots: [{ path: 'x', action: 'Remove' }] }),
        task('ev-fail', { modelMismatch: 'm-fail' }),
        task('ev-skip', { modelMismatch: 'm-skip' }),
        task('ev-done', { modelMismatch: 'm-done' }),
    ];
    const items = [
        { threadId: 'legacy-done', title: null, project: null, outcome: 'done', details: [] },
        { threadId: 'ev-fail', title: null, project: null, outcome: 'failed', details: ['err'], kinds: { model: true } },
        { threadId: 'ev-skip', title: null, project: null, outcome: 'skipped', details: ['skip'], kinds: { model: true } },
        { threadId: 'ev-done', title: null, project: null, outcome: 'done', details: [], kinds: { model: true } },
    ];
    const next = merge.applyBatchOutcomesToTasks(input, items, new Map([['legacy-done', { model: true }]]));
    const byId = Object.fromEntries(next.map(t => [t.threadId, t]));
    assert.equal(byId['legacy-done'].modelMismatch, 'm-old', 'item.kinds 缺失时不得回退用第三参数 Map 猜测清理');
    assert.equal(byId['legacy-done'].staleRoots.length, 1);
    assert.equal(byId['ev-fail'].modelMismatch, 'm-fail');
    assert.equal(byId['ev-skip'].modelMismatch, 'm-skip');
    assert.equal(byId['ev-done'].modelMismatch, undefined);
});

test('H 集成：取消 A 后同 tid B 立即执行 done 不误清也不漏清，只按事件 item.kinds', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: true, executing: false };
    inventoryTasks = [
        p11Inv('t-both-a', '先取消模型后修图', { modelMismatch: 'old-m', oversizedImages: 2 }),
        p11Inv('t-both-b', '先取消图片后修模型', { modelMismatch: 'old-m', oversizedImages: 2 }),
        p11Inv('t-both-fail', 'B失败项', { modelMismatch: 'old-m' }),
        p11Inv('t-both-skip', 'B跳过项', { modelMismatch: 'old-m' }),
    ];
    tasks = [
        p11Diag('t-both-a', '先取消模型后修图', { modelMismatch: 'old-m', oversizedImages: 2 }),
        p11Diag('t-both-b', '先取消图片后修模型', { modelMismatch: 'old-m', oversizedImages: 2 }),
        p11Diag('t-both-fail', 'B失败项', { modelMismatch: 'old-m' }),
        p11Diag('t-both-skip', 'B跳过项', { modelMismatch: 'old-m' }),
    ];
    render();
    await tick();
    navigate('任务');
    await tick();
    await scan();
    for (const title of ['先取消模型后修图', '先取消图片后修模型']) {
        assert.match(p11RowByTitle(title), /模型失效/);
        assert.match(p11RowByTitle(title), /图片瘦身 ×2/);
    }

    // 旧队列 A 入队（t-both-a 模型 A、t-both-b 图片 A），让旧 queueKindsRef 记录 A 的 kinds
    const k = (extra) => ({ model: false, roots: false, lineage: false, migration: false, images: false, cwd: false, ...extra });
    await setQueue([
        { threadId: 't-both-a', status: 'pending', kinds: k({ model: true }) },
        { threadId: 't-both-b', status: 'pending', kinds: k({ images: true }) },
        { threadId: 't-both-fail', status: 'pending', kinds: k({ model: true }) },
        { threadId: 't-both-skip', status: 'pending', kinds: k({ model: true }) },
    ], true);
    await tick();

    // A 被取消：队列清空且不触发 batch-finished（也不再做队列快照刷新）
    queue = { ...queue, queue: { targetModel: 'selected-model', items: [] } };

    // 随后同 tid 入队 B 并立即执行结算：t-both-a 的 B 只修图，t-both-b 的 B 只修模型
    inventoryTasks = [
        p11Inv('t-both-a', '先取消模型后修图', { modelMismatch: 'old-m', oversizedImages: 0 }),
        p11Inv('t-both-b', '先取消图片后修模型', { modelMismatch: null, oversizedImages: 2 }),
        p11Inv('t-both-fail', 'B失败项', { modelMismatch: 'old-m' }),
        p11Inv('t-both-skip', 'B跳过项', { modelMismatch: 'old-m' }),
    ];
    events['auto-repair-batch-finished']?.({
        payload: {
            done: 2, failed: 1, skipped: 1, remaining: 0, elapsedMs: 80, paused: false,
            items: [
                { threadId: 't-both-a', title: '先取消模型后修图', project: 'demo', outcome: 'done', details: ['图片已瘦身'], kinds: k({ images: true }) },
                { threadId: 't-both-b', title: '先取消图片后修模型', project: 'demo', outcome: 'done', details: ['模型已修复'], kinds: k({ model: true }) },
                { threadId: 't-both-fail', title: 'B失败项', project: 'demo', outcome: 'failed', details: ['err'], kinds: k({ model: true }) },
                { threadId: 't-both-skip', title: 'B跳过项', project: 'demo', outcome: 'skipped', details: ['skip'], kinds: k({ model: true }) },
            ],
        },
    });
    await tick();
    await tick();
    await tick();

    // t-both-a：B 修图成功 → 图片 chip 消（inv=0），但模型 A 已取消从未修 → 模型 chip 必须保留
    assert.doesNotMatch(p11RowByTitle('先取消模型后修图'), /图片瘦身 ×/, 'B 图片成功且新 inv=0，图片 chip 应消');
    assert.match(p11RowByTitle('先取消模型后修图'), /模型失效/, '误清防护：已取消的模型 A 不能因 B 图片成功而被误清');

    // t-both-b：B 修模型成功 → 模型 chip 消，但图片 A 已取消 → 图片 chip 必须保留
    assert.match(p11RowByTitle('先取消图片后修模型'), /图片瘦身 ×2/, '漏清防护：B 只修模型不得处理图片，图片 chip 保留');
    assert.doesNotMatch(p11RowByTitle('先取消图片后修模型'), /模型失效/, 'B 模型 done 且事件 kinds.model=true 必须清掉旧模型 chip');

    // 失败/跳过保留
    assert.match(p11RowByTitle('B失败项'), /模型失效/);
    assert.match(p11RowByTitle('B跳过项'), /模型失效/);
});
test('P1-I 行级图片预览入口在普通修复已排队时禁用并说明原因，非排队与 .zst 只读预览不受影响', async () => {
    resetAppHarness();
    queue = {
        ...queue, codex_running: true, executing: false,
        queue: {
            targetModel: 'selected-model',
            items: [{ threadId: 'q-img', title: '已排队图片项', status: 'pending', kinds: { model: true } }],
        },
    };
    inventoryTasks = [
        p11Inv('q-img', '已排队图片项', { oversizedImages: 2, shardFormat: '.jsonl' }),
        p11Inv('n-img', '非排队图片项', { oversizedImages: 2, shardFormat: '.jsonl' }),
        p11Inv('n-zst', '非排队压缩项', { oversizedImages: 0, shardFormat: '.jsonl.zst' }),
    ];
    imageListMock = (args) => ({
        threadId: args.threadId,
        items: args.threadId === 'n-zst' ? [imgItem('z-only', { writable: false })] : [imgItem('w-1')],
        nextCursor: null, sourceFingerprint: 'fp-p1i', writable: args.threadId !== 'n-zst',
    });
    render();
    await tick();
    navigate('任务');
    await tick();
    await tick();

    // 排队任务：行级入口禁用且有明确原因，强制点击也不打开预览、不读图片
    const qBtn = byAria('图片瘦身预览 q-img', 'button');
    assert.equal(qBtn.disabled, true, '普通修复已排队的行级图片入口必须禁用');
    assert.match(qBtn.title ?? '', /排队|队列/, '禁用原因须明确说明排队/队列');
    qBtn.onClick();
    await tick();
    assert.equal(callArgs('list_thread_images').filter(c => c.threadId === 'q-img').length, 0, '排队项不得加载逐图预览');
    assert.equal(nodes.some(e => e.props?.id === 'image-slim-select-title'), false, '排队项不得打开逐图预览弹窗');

    // 非排队普通图片任务：仍可正常打开预览
    const nBtn = byAria('图片瘦身预览 n-img', 'button');
    assert.equal(nBtn.disabled, false);
    nBtn.onClick();
    await tick();
    await tick();
    assert.ok(callArgs('list_thread_images').some(c => c.threadId === 'n-img'), '非排队图片任务正常打开预览');
    buttonExact('关闭').onClick();
    render();

    // 非排队 .zst 只读预览：入口仍可用且能打开只读预览
    const zBtn = byAria('图片瘦身预览 n-zst', 'button');
    assert.equal(zBtn.disabled, false, '非排队 .zst 只读预览不受影响');
    zBtn.onClick();
    await tick();
    await tick();
    assert.ok(callArgs('list_thread_images').some(c => c.threadId === 'n-zst'), '.zst 只读预览正常加载');
    assert.match(html, /\.zst 压缩分片为只读预览/);
});
test('H/I 补口 同 tid 多条 done 按六字段并集且与顺序无关，done+skipped/failed 只用 done kinds，缺 kinds 保守', () => {
    const merge = loadTsModule(path.join(__dirname, 'taskMerge.ts'));
    const entry = (outcome, kinds, extra = {}) => ({
        threadId: 'same-tid', title: null, project: null, outcome, details: [], ...extra,
        ...(kinds !== undefined ? { kinds } : {}),
    });
    const input = [task('same-tid', { modelMismatch: 'm-old', oversizedImages: 4, staleRoots: [{ path: 'x', action: 'Remove' }] })];

    const modelDone = entry('done', { model: true });
    const imgDone = entry('done', { images: true });
    const fwd = merge.applyBatchOutcomesToTasks(input, [modelDone, imgDone]);
    const rev = merge.applyBatchOutcomesToTasks(input, [imgDone, modelDone]);
    assert.deepEqual(fwd, rev, '并集合并必须与同 tid done 项顺序无关');
    assert.equal(fwd[0].modelMismatch, undefined, 'model done 不得被后一条 images done 覆盖');
    assert.equal(fwd[0].oversizedImagesFromInventory, true, 'images done 也不得被遗漏');
    const merged1 = merge.mergeInventoryAndDiag([p11Inv('same-tid', 'same-tid', { oversizedImages: 1 })], fwd)[0];
    assert.equal(merged1.modelMismatch, null);
    assert.equal(merged1.oversizedImages, 1);

    // done(model) + skipped(images)：只用 done 的 model，skipped 的 images 不并入
    const doneSkip = merge.applyBatchOutcomesToTasks(input, [modelDone, entry('skipped', { images: true })])[0];
    assert.equal(doneSkip.modelMismatch, undefined);
    assert.equal(doneSkip.oversizedImagesFromInventory, undefined, 'skipped 的 images kinds 不得并入');
    const mergedSkip = merge.mergeInventoryAndDiag([p11Inv('same-tid', 'same-tid', { oversizedImages: 1 })], [doneSkip])[0];
    assert.equal(mergedSkip.oversizedImages, 4, 'images 仅 skipped 时仍显示原诊断计数，不回退新 inv');

    // done(images) + failed(model)：failed 的 model kinds 不并入
    const imgDoneFailModel = merge.applyBatchOutcomesToTasks(input, [imgDone, entry('failed', { model: true })])[0];
    assert.equal(imgDoneFailModel.oversizedImagesFromInventory, true);
    assert.equal(imgDoneFailModel.modelMismatch, 'm-old', 'failed 的 model kinds 不得并入清理');

    // 一条 done 缺 kinds + 一条 done 有 roots：只并入已知 roots，缺 kinds 项不贡献猜测字段
    const partial = merge.applyBatchOutcomesToTasks(input, [entry('done', undefined), entry('done', { roots: true })])[0];
    assert.deepEqual(partial.staleRoots, []);
    assert.equal(partial.modelMismatch, 'm-old');
});

test('H/I 补口集成 同一批次事件含同 tid 两条 done（model+images）时模型 chip 消除且图片显示新 inv 剩余', async () => {
    resetAppHarness();
    queue = { ...queue, codex_running: true, executing: false };
    inventoryTasks = [p11Inv('t-dual', '双项任务', { modelMismatch: 'old-m', oversizedImages: 4 })];
    tasks = [p11Diag('t-dual', '双项任务', { modelMismatch: 'old-m', oversizedImages: 4 })];
    render();
    await tick();
    navigate('任务');
    await tick();
    await scan();
    assert.match(p11RowByTitle('双项任务'), /模型失效/);
    assert.match(p11RowByTitle('双项任务'), /图片瘦身 ×4/);

    inventoryTasks = [p11Inv('t-dual', '双项任务', { modelMismatch: 'old-m', oversizedImages: 1 })];
    events['auto-repair-batch-finished']?.({
        payload: {
            done: 2, failed: 0, skipped: 0, remaining: 0, elapsedMs: 90, paused: false,
            items: [
                { threadId: 't-dual', title: '双项任务', project: 'demo', outcome: 'done', details: ['模型已修复'], kinds: { model: true } },
                { threadId: 't-dual', title: '双项任务', project: 'demo', outcome: 'done', details: ['图片部分瘦身'], kinds: { images: true } },
            ],
        },
    });
    await tick();
    await tick();
    await tick();

    assert.doesNotMatch(p11RowByTitle('双项任务'), /模型失效/, '同 tid 两条 done 时 model done 不能被 images done 覆盖');
    assert.match(p11RowByTitle('双项任务'), /chip warn-chip">图片瘦身 ×1/, '同 tid 两条 done 时图片回退新 inv 剩余 1');
});
function withSidebarWindow(innerWidth, initialStore = {}) {
    const prevWindow = globalThis.window;
    const store = { ...initialStore };
    const writes = [];
    const listeners = { resize: [] };
    const win = {
        innerWidth,
        localStorage: {
            getItem: (k) => (Object.hasOwn(store, k) ? store[k] : null),
            setItem: (k, v) => { store[k] = String(v); writes.push([k, String(v)]); },
            removeItem: (k) => { delete store[k]; },
        },
        addEventListener: (type, fn) => { if (type === 'resize') listeners.resize.push(fn); },
        removeEventListener: (type, fn) => {
            if (type === 'resize') listeners.resize = listeners.resize.filter(f => f !== fn);
        },
    };
    globalThis.window = win;
    const fireResize = () => { for (const fn of [...listeners.resize]) fn(); };
    const restore = () => { resetAppHarness(); globalThis.window = prevWindow; };
    return { win, store, writes, fireResize, restore, listeners };
}

const sepEl = () => {
    const el = nodes.find(e => e.props && e.props.role === 'separator');
    assert.ok(el, '缺少侧栏拖拽 separator');
    return el;
};
const layoutVar = () => {
    const el = nodes.find(e => e.type === 'div' && e.props.className === 'layout');
    assert.ok(el, '缺少 .layout');
    return el.props.style?.['--side-width'];
};

test('A sidebarLayout 纯函数：默认400与窄窗45vw、240–480显式范围、冲突窗窄窗优先与ARIA一致、持久化解析', () => {
    const m = loadTsModule(path.join(__dirname, 'sidebarLayout.ts'));
    // 默认（storedWidth=null）：默认400，窄窗默认不超过45vw
    assert.deepEqual(m.resolveSidebarWidth(null, 1200), { width: 400, min: 240, max: 480 });
    assert.deepEqual(m.resolveSidebarWidth(null, 920), { width: 400, min: 240, max: 414 });
    assert.deepEqual(m.resolveSidebarWidth(null, 800), { width: 360, min: 240, max: 360 });
    assert.deepEqual(m.resolveSidebarWidth(null, 700), { width: 315, min: 240, max: 315 });
    assert.deepEqual(m.resolveSidebarWidth(420, 600), { width: 270, min: 240, max: 270 });
    // vw<534 时 240 最小与 45vw 冲突：窄窗上限优先，实际 min/max/now 一致且均不超过 45vw
    const narrow = m.resolveSidebarWidth(null, 500);
    assert.equal(narrow.width, 225);
    assert.equal(narrow.min, 225);
    assert.equal(narrow.max, 225);
    assert.ok(narrow.min <= narrow.width && narrow.width <= narrow.max && narrow.width <= 500 * 0.45);

    // 显式用户偏好（已拖拽/已存）：窗口变窄被动受限但不改偏好本身，变宽恢复
    assert.equal(m.resolveSidebarWidth(420, 800).width, 360);
    assert.equal(m.resolveSidebarWidth(420, 1200).width, 420);

    // 显式拖拽/键盘钳制：正常窗 240–480，窄冲突窗上限优先
    assert.equal(m.clampExplicitWidth(100, 920), 240);
    assert.equal(m.clampExplicitWidth(999, 920), 414, '920 窗口手动可达上限也是 45vw=414');
    assert.equal(m.clampExplicitWidth(999, 1200), 480);
    assert.equal(m.clampExplicitWidth(999, 600), 270);
    assert.equal(m.clampExplicitWidth(360.4, 1200), 360);
    assert.equal(m.clampExplicitWidth(400, 500), 225);

    // 持久化解析：只接受有限数字并钳到 240–480，垃圾输入回退 null
    assert.equal(m.parseStoredSidebarWidth('380'), 380);
    assert.equal(m.parseStoredSidebarWidth('100'), 240);
    assert.equal(m.parseStoredSidebarWidth('800'), 480);
    assert.equal(m.parseStoredSidebarWidth('abc'), null);
    assert.equal(m.parseStoredSidebarWidth(''), null);
    assert.equal(m.parseStoredSidebarWidth(null), null);
});

test('A 主侧栏默认宽度/CSS var/角色ARIA、容器自适应 CSS 与正文最小宽度不受影响', () => {
    resetAppHarness();
    const w = withSidebarWindow(1200);
    try {
        render();
        assert.equal(layoutVar(), '400px');
        const sep = sepEl().props;
        assert.equal(sep['aria-orientation'], 'vertical');
        assert.ok(sep['aria-label']);
        assert.equal(sep.tabIndex, 0);
        assert.equal(sep['aria-valuemin'], 240);
        assert.equal(sep['aria-valuemax'], 480);
        assert.equal(sep['aria-valuenow'], 400);

        const css = fs.readFileSync(path.join(__dirname, 'App.css'), 'utf8');
        assert.match(css, /\.side\s*\{[^}]*width:\s*var\(--side-width/);
        assert.match(css, /\.side-resizer\s*\{[^}]*width:\s*[6-8]px/);
        assert.match(css, /\.content\s*\{[^}]*min-width:\s*0[^}]*container-type:\s*inline-size|\.content\s*\{[^}]*container-type:\s*inline-size[^}]*min-width:\s*0/);
        assert.match(css, /@container\s+workspace[^{]*\{[\s\S]*\.usage-plan-row[\s\S]*?grid-template-areas[\s\S]*?reset/);
        assert.match(css, /@container\s+workspace[\s\S]*\.model-field-row[\s\S]*?\.key-pool-meta-grid/);
    } finally {
        w.restore();
    }
});

test('A 拖拽 pointer capture、240–480 边界、双击复位400、键盘左右键与持久化、窄窗限制不覆盖偏好且变宽恢复', async () => {
    resetAppHarness();
    const w = withSidebarWindow(1200);
    try {
        render();
        await tick();
        const captured = [];
        const released = [];
        const target = {
            setPointerCapture: (id) => captured.push(id),
            releasePointerCapture: (id) => released.push(id),
        };
        let prevented = 0;
        const ev = (over = {}) => ({ preventDefault: () => { prevented += 1; }, ...over });
        const nowWidth = () => sepEl().props['aria-valuenow'];
        const dragTo = (targetW, pointerId = 20) => {
          const startW = nowWidth();
          sepEl().props.onPointerDown(ev({ pointerId, clientX: 300, button: 0, currentTarget: target }));
          render();
          sepEl().props.onPointerMove(ev({ pointerId, clientX: 300 + (targetW - startW) }));
          render();
          sepEl().props.onPointerUp(ev({ pointerId, currentTarget: target }));
          render();
        };

        assert.equal(nowWidth(), 400);
        sepEl().props.onPointerDown(ev({ pointerId: 7, clientX: 100, button: 0, currentTarget: target }));
        render();
        assert.deepEqual(captured, [7], 'pointerdown 必须设置 pointer capture');
        sepEl().props.onPointerMove(ev({ pointerId: 99, clientX: 900 }));
        render();
        assert.equal(nowWidth(), 400, '非当前 pointerId 的移动忽略');
        sepEl().props.onPointerMove(ev({ pointerId: 7, clientX: 100 + 500 }));
        render();
        assert.equal(nowWidth(), 480, '拖拽超过上限钳到 480');
        assert.equal(layoutVar(), '480px');
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        sepEl().props.onPointerMove(ev({ pointerId: 7, clientX: -2000 }));
        render();
        assert.equal(nowWidth(), 240, '拖拽低于下限钳到 240');
        sepEl().props.onPointerUp(ev({ pointerId: 7, currentTarget: target }));
        render();
        assert.deepEqual(released, [7]);
        sepEl().props.onPointerMove(ev({ pointerId: 7, clientX: 999 }));
        render();
        assert.equal(nowWidth(), 240, 'pointerup 后不再响应拖动');

        // 键盘左右键微调并持久化
        sepEl().props.onKeyDown(ev({ key: 'ArrowRight' }));
        render();
        assert.equal(nowWidth(), 240 + 16);
        assert.equal(w.store['halcyon.sidebarWidth'], String(240 + 16));
        sepEl().props.onKeyDown(ev({ key: 'ArrowLeft' }));
        render();
        assert.equal(nowWidth(), 240);
        sepEl().props.onKeyDown(ev({ key: 'ArrowLeft' }));
        render();
        assert.equal(nowWidth(), 240, '键盘左键不越过下限');
        assert.ok(prevented > 0);

        // 显式偏好 380：缩窗被动受限不改偏好，手动键盘不超当下 max，变宽恢复偏好
        dragTo(380, 8);
        assert.equal(nowWidth(), 380);
        assert.equal(w.store['halcyon.sidebarWidth'], '380');
        const writesBeforeResize = w.writes.length;

        w.win.innerWidth = 600;
        w.fireResize();
        await tick();
        assert.equal(nowWidth(), 270, '600 窗口被动上限为 45vw=270');
        assert.equal(sepEl().props['aria-valuemin'], 240);
        assert.equal(sepEl().props['aria-valuemax'], 270, '600 窗口 aria-valuemax 必须等于当下可达上限 min(480,270)=270');
        assert.equal(w.writes.length, writesBeforeResize, '被视口限制的被动宽度不得写回覆盖 localStorage 偏好');
        assert.equal(w.store['halcyon.sidebarWidth'], '380');

        w.win.innerWidth = 1200;
        w.fireResize();
        await tick();
        assert.equal(nowWidth(), 380, '未被手动改动偏好时变宽恢复 380');

        // 手动键盘在当前窄窗不超当下 max 270
        w.win.innerWidth = 600;
        w.fireResize();
        await tick();
        sepEl().props.onKeyDown(ev({ key: 'ArrowRight' }));
        render();
        assert.equal(nowWidth(), 270);
        assert.equal(sepEl().props['aria-valuemax'], 270);

        // 窄窗 <534 冲突时 ARIA min/max/now 与实际一致；双击偏好回 400 但窄窗当下仍受限，变宽恢复 400
        w.win.innerWidth = 500;
        w.fireResize();
        await tick();
        assert.deepEqual(
            [sepEl().props['aria-valuemin'], sepEl().props['aria-valuenow'], sepEl().props['aria-valuemax']],
            [225, 225, 225],
        );
        sepEl().props.onDoubleClick(ev({}));
        await tick();
        assert.equal(w.store['halcyon.sidebarWidth'], '400', '双击持久化复位偏好 400');
        assert.equal(nowWidth(), 225, '窄窗当下仍受 45vw 上限约束');
        w.win.innerWidth = 1200;
        w.fireResize();
        await tick();
        assert.equal(nowWidth(), 400, '变宽后双击复位 400 生效');

        // 重挂载读取 localStorage 持久化宽度
        w.store['halcyon.sidebarWidth'] = '360';
        resetAppHarness();
        render();
        await tick();
        assert.equal(nowWidth(), 360);
        assert.equal(layoutVar(), '360px');
    } finally {
        w.restore();
    }
});
test('A 920 与 800 默认宽度验收契约：默认侧栏 400/360、正文 520/440、防溢出而非 overflow:hidden 掩盖', () => {
    const m = loadTsModule(path.join(__dirname, 'sidebarLayout.ts'));
    const css = fs.readFileSync(path.join(__dirname, 'App.css'), 'utf8');
    const cases = [
        { vw: 920, side: 400, mainCw: 520 },
        { vw: 800, side: 360, mainCw: 440 },
    ];
    for (const c of cases) {
        assert.equal(m.resolveSidebarWidth(null, c.vw).width, c.side, c.vw + ' 默认侧栏宽度');
        assert.equal(c.vw - c.side, c.mainCw);
        // 卡片内部可用宽度 = clientWidth - .content 左右 padding(64) - 卡片边框/padding(34)，需容下自适应轨道
        const cardInner = c.mainCw - 64 - 34;
        assert.ok(cardInner >= 340, c.vw + ' 卡片内宽足够容纳双列自适应行');
    }
    const contentRule = css.match(/\.content\s*\{[^}]*\}/)?.[0] ?? '';
    assert.match(contentRule, /overflow-y:\s*auto/);
    assert.doesNotMatch(contentRule, /overflow(-x)?\s*:\s*hidden/, '不得用 overflow:hidden 掩盖横向溢出');
    assert.match(contentRule, /min-width:\s*0/);

    const barRule = css.match(/\.tc-batch-bar\s*\{[^}]*\}/)?.[0] ?? '';
    const actionsRule = css.match(/\.tc-batch-actions\s*\{[^}]*\}/)?.[0] ?? '';
    assert.match(barRule, /flex-wrap:\s*wrap/);
    assert.match(actionsRule, /flex-wrap:\s*wrap/);
    assert.match(actionsRule, /flex-shrink:\s*1/);
    assert.doesNotMatch(actionsRule, /flex-wrap:\s*nowrap/);
    assert.match(css, /\.usage-col-detail\s*\{[^}]*white-space:\s*normal/);
    const containerBlock = css.match(/@container workspace \(max-width: 560px\)\s*\{[\s\S]*?\n\}/)?.[0] ?? '';
    assert.ok(containerBlock.includes('"detail reset"'), '自适应用量网格包含 detail reset 区域');
    assert.match(containerBlock, /grid-template-columns:\s*minmax\(0, 1fr\) auto/);
});
const wsMain = (which) => {
    const el = nodes.find(e => e.type === 'main' && e.props && e.props['data-workspace'] === which);
    assert.ok(el, '缺少工作区 main ' + which);
    return el;
};
const isSuspendedMain = (el) => typeof el.props.className === 'string' && el.props.className.split(' ').includes('workspace-suspended');
const visibleMainCount = () => nodes.filter(e => e.type === 'main' && e.props['aria-hidden'] !== true && e.props['aria-hidden'] !== 'true').length;
const layoutEsc = (over = {}) => {
    const layout = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' && e.props.className.split(' ').includes('layout'));
    assert.ok(layout && typeof layout.props.onKeyDown === 'function', 'layout 需有键盘 Esc 处理');
    const ev = {
        key: 'Escape', defaultPrevented: false,
        target: { closest: () => null },
        preventDefault() { this.defaultPrevented = true; },
        stopPropagation() {},
        ...over,
    };
    layout.props.onKeyDown(ev);
    render();
    return ev;
};
const settingsNavLabels = () => {
    const aside = nodes.find(e => e.type === 'aside' && e.props.className === 'side');
    const h = ssr(aside);
    return [...h.matchAll(/class="settings-nav-item[^"]*"[^>]*><span>([^<]+)<\/span>/g)].map(m => m[1]);
};
const inMain = (which, pred) => {
    const allMains = nodes.filter(e => e.type === 'main' && e.props && e.props['data-workspace']);
    const target = allMains.find(m => m.props['data-workspace'] === which);
    assert.ok(target, '缺少 main ' + which);
    const i = nodes.indexOf(target);
    const later = allMains.map(m => nodes.indexOf(m)).filter(idx => idx > i);
    const end = later.length ? Math.min(...later) : nodes.length;
    return nodes.slice(i, end).find(pred);
};
const settingsCatBtn = (label) => {
    const b = nodes.find(e => e.type === 'button' && typeof e.props.className === 'string' && e.props.className.startsWith('settings-nav-item') && ssr(e).includes('<span>' + label + '</span>'));
    assert.ok(b, '缺少设置分类按钮 ' + label);
    return b.props;
};
const settingsHeading = () => {
    const h3 = inMain('settings', e => e.type === 'h3');
    return h3 ? [].concat(h3.props.children).join('') : '';
};

test('B 设置内嵌：同一 side 品牌/返回/四分类、无遮罩关闭X、三入口返回点不被切换或重复事件覆盖', async () => {
    resetAppHarness();
    appInfoMock = async () => ({ version: '1.1.0', product: 'Codex Switch', update_status: '有更新', available_version: '1.2.0' });
    inventoryTasks = [p11Inv('t1', '任务甲', { modelMismatch: 'm' })];
    render();
    await tick();
    await tick();
    navigate('任务');
    await tick();

    // 入口 1：设置按钮 -> general
    nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
    await tick();
    const side = nodes.find(e => e.type === 'aside' && e.props.className === 'side');
    const sideHtml = ssr(side);
    const iBrand = sideHtml.indexOf('brand-status');
    const iBack = sideHtml.indexOf('←返回应用');
    const iFirstCat = sideHtml.indexOf('全局与接入');
    assert.ok(iBrand >= 0 && iBrand < iBack && iBack < iFirstCat, '顺序应为品牌/状态 -> ←返回应用 -> 四分类');
    assert.deepEqual(settingsNavLabels(), ['全局与接入', '上游入口', '兼容自检', '关于与更新']);
    assert.equal(nodes.filter(e => e.type === 'dialog').length, 0, '内嵌设置不得渲染 dialog');
    assert.equal(nodes.some(e => e.props?.['aria-label'] === '关闭设置' || e.props?.className?.includes('settings-modal-close')), false, '无关闭 X');
    assert.equal(nodes.some(e => typeof e.props?.className === 'string' && e.props.className.split(' ').includes('modal-overlay')), false, '无遮罩 overlay');
    assert.equal(settingsHeading(), '全局与接入');
    assert.equal(isSuspendedMain(wsMain('main')), true);
    assert.equal(isSuspendedMain(wsMain('settings')), false);
    assert.equal(visibleMainCount(), 1, '任意时刻只暴露一个可见 main 地标');

    // 分类切换 + 重复事件不得覆盖首次返回点（首次进入时 page 是 repair）
    settingsCatBtn('兼容自检').onClick();
    render();
    assert.equal(settingsHeading(), '兼容自检');
    events['navigate-about']?.();
    await tick();
    events['navigate-about']?.();
    await tick();
    assert.equal(settingsHeading(), '关于与更新');
    const aboutBtn = nodes.find(e => e.type === 'button' && e.props.className?.startsWith('settings-nav-item') && ssr(e).includes('关于与更新'));
    assert.match(ssr(aboutBtn), /nav-dot/, '关于与更新分类保留更新红点');


    const escEv = layoutEsc();
    assert.equal(escEv.defaultPrevented, true);
    assert.equal(isSuspendedMain(wsMain('settings')), true);
    assert.equal(isSuspendedMain(wsMain('main')), false);
    assert.equal(nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn') !== undefined, true);
    const activeNav = nodes.find(e => e.type === 'button' && e.props.className?.includes('nav-item active'));
    assert.equal([].concat(activeNav.props.children).join(''), '任务', 'Esc 回到设置前 page=repair');

    // 入口 3：navigate-about 直接进 about，点「←返回应用」回 repair
    events['navigate-about']?.();
    await tick();
    assert.equal(settingsHeading(), '关于与更新');
    const backBtn = nodes.find(e => e.type === 'button' && e.props.className === 'side-back-btn');
    assert.ok(backBtn);
    backBtn.props.onClick();
    await tick();
    const activeNav2 = nodes.find(e => e.type === 'button' && e.props.className?.includes('nav-item active'));
    assert.equal([].concat(activeNav2.props.children).join(''), '任务');

    // 入口 2：onGoSettings -> entries；已打开时重复触发 onGoSettings 与 navigate-about 也不覆盖返回点
    navigate('用量');
    await tick();
    buttonExact('前往设置添加入口').onClick();
    await tick();
    assert.equal(settingsHeading(), '上游入口');
    const repeatGo = inMain('main', e => e.type === 'button' && e.props.children === '前往设置添加入口');
    assert.ok(repeatGo, 'usage 页的 UsagePage 在设置打开时仍挂载隐藏');
    repeatGo.props.onClick();
    render();
    events['navigate-about']?.();
    await tick();
    assert.equal(settingsHeading(), '关于与更新');
    layoutEsc();
    const activeNav3 = nodes.find(e => e.type === 'button' && e.props.className?.includes('nav-item active'));
    assert.equal([].concat(activeNav3.props.children).join(''), '用量');
});

test('B 保留主页面实例/过滤/勾选/折叠/滚动机制与设置表单草稿状态', async () => {
    resetAppHarness();
    inventoryTasks = [
        p11Inv('keep-a', '筛选目标甲', { modelMismatch: 'old-m', project: 'projA', updatedAt: 2000 }),
        p11Inv('keep-b', '另一项目乙', { project: 'projB', updatedAt: 1000 }),
    ];
    render();
    await tick();
    navigate('任务');
    await tick();

    const searchInput = () => inMain('main', e => e.type === 'input' && typeof e.props.placeholder === 'string' && e.props.placeholder.includes('搜索标题'));
    const filterSelect = () => inMain('main', e => e.type === 'select' && e.props['aria-label'] === '状态筛选');
    searchInput().props.onChange({ target: { value: '筛选目标' } });
    filterSelect().props.onChange({ target: { value: 'needs_repair' } });
    render();
    const rowCb = () => inMain('main', e => e.type === 'input' && e.props.type === 'checkbox' && e.props['aria-label'] === '筛选目标甲');
    assert.ok(rowCb(), '筛选后目标任务可见可勾选');
    if (!rowCb().props.checked) rowCb().props.onChange();
    render();
    assert.equal(rowCb().props.checked, true, '点击后任务已勾选');

    // 折叠项目 A，检查 aria-expanded=false 与勾选状态在进出设置后都保留
    const projBtn = () => inMain('main', e => e.type === 'button' && e.props.className === 'project-name-button');
    projBtn().props.onClick();
    render();
    assert.equal(projBtn().props['aria-expanded'], false);

    nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
    await tick();
    assert.equal(wsMain('main').props.hidden, undefined, '主工作区不使用 hidden/display:none 隐藏以保留 scrollTop');
    assert.equal(isSuspendedMain(wsMain('main')), true);
    assert.equal(wsMain('main').props.inert, true);

    // 设置内编辑全局表单草稿
    const listenInput = () => inMain('settings', e => e.type === 'input' && e.props['aria-label'] === '监听地址（仅回环）');
    assert.ok(listenInput(), '设置内嵌复用 SettingsPage 监听地址表单');
    listenInput().props.onChange({ target: { value: '127.0.0.1:8799' } });
    render();
    assert.equal(listenInput().props.value, '127.0.0.1:8799');

    layoutEsc();
    await tick();
    assert.equal(isSuspendedMain(wsMain('main')), false);
    assert.equal(projBtn().props['aria-expanded'], false, '折叠局部状态未因进设置丢失');
    assert.equal(searchInput().props.value, '筛选目标', '过滤输入局部状态未丢失');
    assert.equal(filterSelect().props.value, 'needs_repair', '筛选下拉局部状态未丢失');
    // 取消折叠后勾选仍在
    projBtn().props.onClick();
    render();
    assert.equal(rowCb().props.checked, true, '勾选项局部状态未丢失');

    // 关闭后设置面板仍挂载隐藏（保留设置内草稿与设置滚动容器），重新打开草稿仍在
    assert.equal(isSuspendedMain(wsMain('settings')), true);
    assert.equal(listenInput().props.value, '127.0.0.1:8799', '关闭后设置表单组件未卸载、草稿保留');
    nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
    await tick();
    assert.equal(listenInput().props.value, '127.0.0.1:8799', '重新打开后设置草稿仍在');

    const css = fs.readFileSync(path.join(__dirname, 'App.css'), 'utf8');
    const suspendedRule = css.match(/\.workspace-suspended\s*\{[^}]*\}/)?.[0] ?? '';
    assert.match(suspendedRule, /visibility:\s*hidden/);
    assert.doesNotMatch(suspendedRule, /display\s*:\s*none/, 'scroll 容器隐藏不能用 display:none，否则浏览器 scrollTop 丢失');
});

test('B 子 dialog Esc 守卫：div[role=dialog]、.modal-overlay、dialog[open] 均不连带退出设置', async () => {
    resetAppHarness();
    const prevDoc = globalThis.document;
    let childOpenInDom = false;
    globalThis.document = {
        activeElement: null,
        querySelector: () => (childOpenInDom ? { tagName: 'DIV' } : null),
    };
    try {
        render();
        await tick();
        navigate('任务');
        await tick();
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();

        // 1) target.closest 命中 div[role=dialog]
        layoutEsc({ target: { closest: (sel) => (sel.includes('[role="dialog"]') ? { cls: 'role-dialog' } : null) } });
        assert.equal(isSuspendedMain(wsMain('settings')), false, 'target 在 div[role=dialog] 内 Esc 不退设置');

        // 2) target.closest 命中 .modal-overlay
        layoutEsc({ target: { closest: (sel) => (sel.includes('.modal-overlay') ? { cls: 'overlay' } : null) } });
        assert.equal(isSuspendedMain(wsMain('settings')), false, 'target 在 .modal-overlay 内 Esc 不退设置');

        // 3) target.closest 命中 dialog[open]
        layoutEsc({ target: { closest: (sel) => (sel.includes('dialog[open]') ? { tag: 'dialog' } : null) } });
        assert.equal(isSuspendedMain(wsMain('settings')), false, 'target 在 dialog[open] 内 Esc 不退设置');

        // 4) document.querySelector 检测到打开中的子弹窗（焦点不在弹窗内也不退设置）
        childOpenInDom = true;
        const evBlocked = layoutEsc({ target: { closest: () => null } });
        assert.equal(evBlocked.defaultPrevented, false, '子弹窗打开时 settings 不抢 preventDefault，让子弹窗自行处理 Esc');
        assert.equal(isSuspendedMain(wsMain('settings')), false, 'document 存在打开子弹窗时不退设置');

        // 5) 子弹窗关闭后 Esc 正常退出设置
        childOpenInDom = false;
        layoutEsc({ target: { closest: () => null } });
        assert.equal(isSuspendedMain(wsMain('settings')), true, '子弹窗关闭后 Esc 正常退出设置');
    } finally {
        resetAppHarness();
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
    }
});

test('B 无障碍：返回焦点恢复、autoFocus/Tab 可聚焦、方向键导航、ARIA 与可见焦点 CSS', async () => {
    resetAppHarness();
    const prevDoc = globalThis.document;
    let focusCount = 0;
    const fakeTrigger = { focus: () => { focusCount += 1; } };
    globalThis.document = { activeElement: fakeTrigger, querySelector: () => null };
    try {
        render();
        await tick();
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();

        const back = nodes.find(e => e.type === 'button' && e.props.className === 'side-back-btn').props;
        assert.equal(back.autoFocus, true);
        assert.equal(back.type, 'button');
        assert.ok(back.tabIndex === undefined || back.tabIndex === 0, '返回按钮 Tab 可聚焦');

        const navButtons = nodes.filter(e => e.type === 'button' && e.props.className?.startsWith('settings-nav-item'));
        assert.equal(navButtons.length, 4);
        for (const b of navButtons) assert.ok(b.props.tabIndex === undefined || b.props.tabIndex === 0, '分类按钮 Tab 可聚焦');
        const activeBtn = navButtons.find(b => b.props.className.includes('active'));
        assert.equal(activeBtn.props['aria-current'], 'page');
        const nav = nodes.find(e => e.type === 'nav' && e.props['aria-label'] === '设置分类');
        assert.ok(nav && typeof nav.props.onKeyDown === 'function');

        // 方向键移动焦点并切换分类，不退出设置
        const focused = [];
        const mockBtns = ['general', 'entries', 'compat', 'about'].map(k => ({ dataset: { tab: k }, focus() { focused.push(k); } }));
        const currentTarget = { querySelectorAll: () => mockBtns };
        let pd = false;
        nav.props.onKeyDown({ key: 'ArrowDown', currentTarget, target: mockBtns[0], preventDefault: () => { pd = true; }, stopPropagation() {} });
        render();
        assert.equal(pd, true);
        assert.deepEqual(focused, ['entries']);
        assert.equal(settingsHeading(), '上游入口');
        assert.equal(isSuspendedMain(wsMain('settings')), false);

        focused.length = 0;
        nav.props.onKeyDown({ key: 'ArrowUp', currentTarget, target: mockBtns[0], preventDefault() {}, stopPropagation() {} });
        render();
        assert.deepEqual(focused, ['about'], 'ArrowUp 从首项环绕到末项');

        assert.equal(focusCount, 0, '分类切换不触发返回焦点恢复');
        layoutEsc();
        await tick();
        assert.equal(focusCount, 1, 'Esc 退出设置后焦点恢复到打开前触发元素');

        // 再次打开并点返回，同样恢复焦点
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();
        nodes.find(e => e.type === 'button' && e.props.className === 'side-back-btn').props.onClick();
        await tick();
        assert.equal(focusCount, 2, '返回按钮退出同样恢复焦点');

        assert.equal(visibleMainCount(), 1, '返回后仅一个可见 main');
        const css = fs.readFileSync(path.join(__dirname, 'App.css'), 'utf8');
        for (const sel of ['side-back-btn', 'settings-nav-item', 'side-resizer']) {
            const re = new RegExp('\\.' + sel + ':focus-visible[^{]*\\{[^}]*outline\\s*:');
            assert.match(css, re, sel + ' 需要可见 :focus-visible 焦点框');
        }
    } finally {
        resetAppHarness();
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
    }
});

test('A 偏好边界：1280拖480缩窗500锁死时按键或无效拖拽不覆盖480偏好，变宽恢复480，双击单独回400', async () => {
    resetAppHarness();
    const w = withSidebarWindow(1280);
    try {
        render();
        await tick();
        const target = { setPointerCapture() {}, releasePointerCapture() {} };
        const ev = (over = {}) => ({ preventDefault() {}, ...over });
        const nowW = () => sepEl().props['aria-valuenow'];

        // 1280 下拖到 480
        sepEl().props.onPointerDown(ev({ pointerId: 31, clientX: 100, button: 0, currentTarget: target }));
        sepEl().props.onPointerMove(ev({ pointerId: 31, clientX: 100 + 200 }));
        sepEl().props.onPointerUp(ev({ pointerId: 31, currentTarget: target }));
        render();
        assert.equal(nowW(), 480);
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        // 缩到 500：被动 cap 225（min=now=max=225），偏好与 localStorage 仍为 480
        w.win.innerWidth = 500;
        w.fireResize();
        await tick();
        assert.deepEqual([sepEl().props['aria-valuemin'], nowW(), sepEl().props['aria-valuemax']], [225, 225, 225]);
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        // 锁死区间按右/左与无效拖拽：宽度未变，绝不可写回 localStorage 或覆盖偏好
        const writesBefore = w.writes.length;
        sepEl().props.onKeyDown(ev({ key: 'ArrowRight' }));
        render();
        sepEl().props.onKeyDown(ev({ key: 'ArrowLeft' }));
        render();
        assert.equal(w.writes.length, writesBefore, '锁死区间键盘无效操作不得写 localStorage');
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        sepEl().props.onPointerDown(ev({ pointerId: 32, clientX: 100, button: 0, currentTarget: target }));
        sepEl().props.onPointerMove(ev({ pointerId: 32, clientX: 110 })); // 拖出但仍被钳到 225 == 当前宽
        sepEl().props.onPointerMove(ev({ pointerId: 32, clientX: 100 })); // 回到原起点也无变化
        sepEl().props.onPointerUp(ev({ pointerId: 32, currentTarget: target }));
        render();
        assert.equal(w.writes.length, writesBefore, '宽度未变化的拖拽移动不得覆盖偏好');
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        // 变宽后恢复 480
        w.win.innerWidth = 1280;
        w.fireResize();
        await tick();
        assert.equal(nowW(), 480, '原 480 偏好未丢失，变宽恢复 480');
        assert.equal(w.store['halcyon.sidebarWidth'], '480');

        // 双击单独处理：即使在窄窗锁死 225，双击仍显式复位并持久化偏好 400
        w.win.innerWidth = 500;
        w.fireResize();
        await tick();
        sepEl().props.onDoubleClick(ev({}));
        await tick();
        assert.equal(w.store['halcyon.sidebarWidth'], '400');
        w.win.innerWidth = 1280;
        w.fireResize();
        await tick();
        assert.equal(nowW(), 400, '双击后变宽恢复复位值 400');
    } finally {
        w.restore();
    }
});
test('返回焦点纯函数：优先文档内可用原目标，detached/body/disabled 回退主侧栏设置按钮并 preventScroll', () => {
    const fr = loadTsModule(path.join(__dirname, 'focusRestore.ts'));
    const fakeBody = { tag: 'BODY' };
    const calls = [];
    const makeEl = (isConnected, extra = {}) => ({ isConnected, focus: (opts) => calls.push([opts]), ...extra });

    const sideFallback = makeEl(true);
    const connectedPref = makeEl(true);
    assert.equal(fr.resolveReturnFocusTarget(connectedPref, sideFallback, fakeBody), connectedPref, '仍在文档内的原目标优先');
    assert.equal(fr.resolveReturnFocusTarget(makeEl(false), sideFallback, fakeBody), sideFallback, 'detached 原目标回退主侧栏设置按钮');
    assert.equal(fr.resolveReturnFocusTarget(fakeBody, sideFallback, fakeBody), sideFallback, '原目标是 BODY（无有效焦点）时回退主侧栏设置按钮');
    assert.equal(fr.resolveReturnFocusTarget(makeEl(true, { disabled: true }), sideFallback, fakeBody), sideFallback, '禁用控件视为不可聚焦并回退');
    assert.equal(fr.resolveReturnFocusTarget(null, sideFallback, fakeBody), sideFallback);

    calls.length = 0;
    const ok1 = fr.restoreReturnFocus(makeEl(false), sideFallback, fakeBody);
    assert.equal(ok1, true);
    assert.deepEqual(calls, [[{ preventScroll: true }]], '回退按钮 focus 必须带 preventScroll:true');

    calls.length = 0;
    fr.restoreReturnFocus(connectedPref, sideFallback, fakeBody);
    assert.deepEqual(calls, [[{ preventScroll: true }]], '原目标恢复同样带 preventScroll:true');

    // 两者均不可用时安全返回 false 不抛错
    assert.equal(fr.restoreReturnFocus(makeEl(false), makeEl(false), fakeBody), false);
});
test('P2-A 设置草稿在分类切换、Esc 退出与 navigate-about 重进后仍保留，非活动区 hidden/inert', async () => {
    resetAppHarness();
    render();
    await tick();
    nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
    await tick();

    const listenInput = () => inMain('settings', e => e.type === 'input' && e.props['aria-label'] === '监听地址（仅回环）');
    const initialVal = listenInput().props.value;
    assert.ok(initialVal, '初始监听地址非空');
    listenInput().props.onChange({ target: { value: '127.0.0.1:8891' } });
    render();
    assert.equal(listenInput().props.value, '127.0.0.1:8891');

    const pane = (key) => inMain('settings', e => e.props && e.props['data-settings-pane'] === key);
    for (const tabLabel of ['兼容自检', '关于与更新', '上游入口', '全局与接入']) {
        settingsCatBtn(tabLabel).onClick();
        render();
        assert.equal(listenInput().props.value, '127.0.0.1:8891', '切到 ' + tabLabel + ' 再回全局草稿不丢');
        // 非活动 pane 的组件仍在树中（草稿实例常驻），但 wrapper hidden + inert + aria-hidden
        const activeKeys = { '全局与接入': 'general', '上游入口': 'entries', '兼容自检': 'compat', '关于与更新': 'about' };
        for (const key of ['general', 'entries', 'compat', 'about']) assert.ok(pane(key), 'pane 实例常驻挂载: ' + key);
        for (const key of ['general', 'entries', 'compat', 'about']) {
            const p = pane(key);
            const shouldActive = key === activeKeys[tabLabel];
            assert.equal(Boolean(p.props.hidden), !shouldActive, key + ' hidden 状态与活动分类一致');
            assert.equal(Boolean(p.props.inert), !shouldActive, key + ' inert 状态与活动分类一致');
            assert.equal(Boolean(p.props['aria-hidden']), !shouldActive, key + ' aria-hidden 一致');
        }
    }

    // Esc 退出设置，再由 navigate-about 重进，切回全局草稿仍在（设置会话内保留）
    layoutEsc();
    await tick();
    assert.equal(isSuspendedMain(wsMain('settings')), true);
    events['navigate-about']?.();
    await tick();
    assert.equal(settingsHeading(), '关于与更新');
    settingsCatBtn('全局与接入').onClick();
    render();
    assert.equal(listenInput().props.value, '127.0.0.1:8891', 'Esc 退出后由 navigate-about 重进再切回全局草稿仍保留');
});

test('P2-A 密钥硬边界：密钥明文仅在未关闭子弹窗内，取消关闭后 DOM 零残留、重开密码框为空', async () => {
    resetAppHarness();
    secretPoolStore = { 'entry-x::default': '***1234' };
    const row = { ...blankPoolRow('entry-x', false), display_name: '入口X', upstream: 'https://x.example/v1', models: [{ id: 'm1' }] };
    const initialBase = loadTsModule(path.join(__dirname, 'types.ts')).toConfig([row], loadTsModule(path.join(__dirname, 'types.ts')).emptyConfig);
    const cfgInvokeOrig = mocks['@tauri-apps/api/core'].invoke;
    // 直接用 App 级 get_config 返回含该入口的配置
    mocks['@tauri-apps/api/core'].invoke = async (cmd, args) => {
        if (cmd === 'get_config') return { config: initialBase, source: 'test' };
        return cfgInvokeOrig(cmd, args);
    };
    try {
        render();
        await tick();
        await tick();
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();
        settingsCatBtn('上游入口').onClick();
        render();

        const editBtn = inMain('settings', e => e.type === 'button' && e.props.children === '编辑');
        assert.ok(editBtn, '上游入口编辑按钮存在');
        editBtn.props.onClick();
        render();
        const pwd = nodes.find(e => e.type === 'input' && e.props.type === 'password');
        assert.ok(pwd, '子弹窗密码输入框存在');
        pwd.props.onChange({ target: { value: 'sk-SECRET-DRAFT-999' } });
        render();
        assert.ok(nodes.some(e => e.type === 'input' && e.props.type === 'password' && e.props.value === 'sk-SECRET-DRAFT-999'));

        assert.ok(nodes.some(e => e.props?.role === 'dialog'), '入口子弹窗 role=dialog 存在');
        const cancelInDialog = nodes.filter(e => e.type === 'button' && e.props.children === '取消').at(-1);
        assert.ok(cancelInDialog, '取消按钮存在');
        cancelInDialog.props.onClick();
        render();

        assert.equal(nodes.some(e => e.props?.role === 'dialog'), false, '取消后子弹窗已卸载');
        assert.doesNotMatch(html, /sk-SECRET-DRAFT-999/, '关闭后 DOM 不含密钥明文残留');
        for (const inp of nodes.filter(e => e.type === 'input' && e.props.type === 'password')) {
            assert.equal(inp.props.value ?? '', '', '所有密码输入框值为空');
        }
        // 切分类再回来重开，密码草稿仍为空
        settingsCatBtn('兼容自检').onClick();
        render();
        settingsCatBtn('上游入口').onClick();
        render();
        inMain('settings', e => e.type === 'button' && e.props.children === '编辑').props.onClick();
        render();
        const pwd2 = nodes.find(e => e.type === 'input' && e.props.type === 'password');
        assert.ok(pwd2);
        assert.equal(pwd2.props.value ?? '', '', '重开子弹窗密码输入框为空，未保留密钥草稿');
    } finally {
        mocks['@tauri-apps/api/core'].invoke = cfgInvokeOrig;
        resetAppHarness();
    }
});

test('P2-B 焦点圈定纯函数：Tab/Shift+Tab 双向循环、边界回绕、空容器兜底且 Escape 仅触发子弹窗关闭', () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));
    assert.equal(typeof ft.handleModalTrapKeyDown, 'function');
    assert.equal(typeof ft.nextTrapFocusIndex, 'function');

    assert.equal(ft.nextTrapFocusIndex(0, 3, false), 1);
    assert.equal(ft.nextTrapFocusIndex(2, 3, false), 0, '末位 Tab 回首位');
    assert.equal(ft.nextTrapFocusIndex(0, 3, true), 2, '首位 Shift+Tab 回末位');
    assert.equal(ft.nextTrapFocusIndex(-1, 3, false), 0, '焦点不在列表内 Tab 进首位');
    assert.equal(ft.nextTrapFocusIndex(-1, 3, true), 2, '焦点不在列表内 Shift+Tab 回末位');
    assert.equal(ft.nextTrapFocusIndex(0, 0, false), -1);

    const mkEl = (extra = {}) => ({
        isConnected: true,
        focusOpts: [],
        focus(opts) { this.focusOpts.push(opts); },
        getClientRects: () => [1],
        closest: () => null,
        getAttribute: () => null,
        ...extra,
    });
    const a = mkEl();
    const b = mkEl();
    const hiddenEl = mkEl({ getClientRects: () => [] });
    const inertEl = mkEl({ closest: (sel) => (sel === '[inert]' ? {} : null) });
    const minusOne = mkEl({ getAttribute: (n) => (n === 'tabindex' ? '-1' : null) });
    const closedDetailsEl = mkEl({ closest: (sel) => (sel === 'details:not([open])' ? {} : null) });
    const all = [a, hiddenEl, b, inertEl, minusOne, closedDetailsEl];
    const container = { items: [a, b], querySelectorAll: () => all, focusOpts: [], focus(opts) { this.focusOpts.push(opts); } };

    assert.deepEqual(ft.getFocusableElements(container), [a, b], '排除不可见、inert、闭合 details 内与 tabindex=-1 控件');

    const mkEv = (key, extra = {}) => ({
        key, shiftKey: false, defaultPrevented: false, preventCount: 0, stopCount: 0,
        preventDefault() { this.preventCount += 1; this.defaultPrevented = true; },
        stopPropagation() { this.stopCount += 1; },
        ...extra,
    });
    let escapeCount = 0;
    const onEscape = () => { escapeCount += 1; };

    // Tab 首位→次位→回首位；Shift+Tab 反向循环
    let ev = mkEv('Tab', { target: a });
    assert.equal(ft.handleModalTrapKeyDown(ev, container, onEscape, a), true);
    assert.equal(ev.preventCount, 1);
    assert.deepEqual(b.focusOpts, [{ preventScroll: true }]);

    ev = mkEv('Tab', { target: b });
    ft.handleModalTrapKeyDown(ev, container, onEscape, b);
    assert.equal(a.focusOpts.length, 1, '末位 Tab 回绕到首位');

    ev = mkEv('Tab', { shiftKey: true, target: a });
    ft.handleModalTrapKeyDown(ev, container, onEscape, a);
    assert.equal(b.focusOpts.length, 2, '首位 Shift+Tab 回绕到末位且不离开弹窗');

    ev = mkEv('Tab', { shiftKey: true, target: {} });
    ft.handleModalTrapKeyDown(ev, container, onEscape, mkEl());
    assert.equal(b.focusOpts.length, 3, '焦点在容器外按 Shift+Tab 回末位仍在弹窗内');

    // 无可见控件时回退聚焦容器自身
    const emptyContainer = { querySelectorAll: () => [], focusOpts: [], focus(opts) { this.focusOpts.push(opts); } };
    ev = mkEv('Tab');
    assert.equal(ft.handleModalTrapKeyDown(ev, emptyContainer, onEscape), true);
    assert.deepEqual(emptyContainer.focusOpts, [{ preventScroll: true }]);

    // Escape 只关闭子弹窗并阻断冒泡（不连带退出设置）；其他按键不拦截
    ev = mkEv('Escape');
    assert.equal(ft.handleModalTrapKeyDown(ev, container, onEscape), true);
    assert.equal(escapeCount, 1);
    assert.equal(ev.preventCount, 1);
    assert.equal(ev.stopCount, 1);

    for (const key of ['Enter', 'a', 'ArrowDown']) {
        ev = mkEv(key);
        assert.equal(ft.handleModalTrapKeyDown(ev, container, onEscape, a), false);
        assert.equal(ev.preventCount, 0, key + ' 不得 preventDefault');
    }
});

test('P2-B EntryEditorModal 打开期间忽略外部 navigate-about 与分类切换，关闭后无隐藏 dialog 残留', async () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));
    resetAppHarness();
    secretPoolStore = {};
    const row = { ...blankPoolRow('entry-b', false), display_name: '入口B', upstream: 'https://b.example/v1', models: [{ id: 'm1' }] };
    const initialBase = loadTsModule(path.join(__dirname, 'types.ts')).toConfig([row], loadTsModule(path.join(__dirname, 'types.ts')).emptyConfig);
    const cfgInvokeOrig = mocks['@tauri-apps/api/core'].invoke;
    mocks['@tauri-apps/api/core'].invoke = async (cmd, args) => {
        if (cmd === 'get_config') return { config: initialBase, source: 'test' };
        return cfgInvokeOrig(cmd, args);
    };
    try {
        render();
        await tick();
        nodes.find(e => e.type === 'button' && e.props.className === 'side-settings-btn').props.onClick();
        await tick();
        settingsCatBtn('上游入口').onClick();
        render();
        inMain('settings', e => e.type === 'button' && e.props.children === '编辑').props.onClick();
        render();

        const pane = (key) => inMain('settings', e => e.props && e.props['data-settings-pane'] === key);
        assert.ok(nodes.some(e => e.props && e.props.role === 'dialog'), '编辑器子弹窗已打开');
        assert.equal(ft.hasActiveModalTrap(), true, '子弹窗打开期间焦点圈定注册处于活动态');
        const modalCard = nodes.find(e => e.type === 'div' && typeof e.props.className === 'string' && e.props.className.includes('entry-editor-modal'));
        assert.ok(modalCard && modalCard.props.tabIndex === -1, '弹窗卡片容器支持 tabindex=-1 兜底聚焦');

        // 外部 navigate-about 与侧栏分类切换都必须被忽略，不得把弹窗藏进 inert/hidden pane
        events['navigate-about']?.();
        render();
        settingsCatBtn('关于与更新').onClick();
        render();
        assert.equal(settingsHeading(), '上游入口', '子弹窗未关闭前仍停留上游入口');
        assert.equal(Boolean(pane('entries').props.hidden), false);
        assert.equal(Boolean(pane('entries').props.inert), false);
        assert.equal(Boolean(pane('about').props.hidden), true, '关于 pane 不得切到前台');
        assert.ok(nodes.some(e => e.props && e.props.role === 'dialog'), '编辑器仍可见挂载');

        // 关闭子弹窗（取消/关闭）后焦点圈定注销、DOM 无任何 dialog（不存在隐藏但挂载的 dialog），再 Esc 才退出设置
        nodes.filter(e => e.type === 'button' && e.props.children === '取消').at(-1).props.onClick();
        render();
        assert.equal(ft.hasActiveModalTrap(), false, '关闭后焦点圈定注册释放');
        assert.equal(nodes.some(e => e.props && e.props.role === 'dialog' || e.props && typeof e.props.className === 'string' && e.props.className.includes('modal-overlay')), false, '关闭后不存在挂载的 dialog/overlay');
        assert.equal(isSuspendedMain(wsMain('settings')), false, '第一次关闭仅关编辑器，设置仍打开');

        layoutEsc();
        await tick();
        assert.equal(isSuspendedMain(wsMain('settings')), true, '第二次 Esc 才退出设置');
    } finally {
        mocks['@tauri-apps/api/core'].invoke = cfgInvokeOrig;
        resetAppHarness();
        assert.equal(ft.hasActiveModalTrap(), false, 'reset 后无焦点圈定令牌泄漏');
    }
});

test('P2-B UsageDialog 使用共享焦点圈定并在关闭卸载后释放活动注册', async () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));
    const RealUsageDialog = loadTsModule(path.join(__dirname, 'UsageDialog.tsx')).default;
    resetAppHarness();

    // 使用 harness 的 useState hook 上下文
    const HookHost = () => {
        const [open, setOpen] = mocks.react.useState(true);
        return open
            ? jsx.jsx(RealUsageDialog, {
                routeName: 'demo',
                upstream: 'https://example.invalid/v1',
                initial: null,
                onApply: () => {},
                onClose: () => setOpen(false),
            })
            : null;
    };
    await renderElement(() => jsx.jsx(HookHost, {}));
    assert.equal(ft.hasActiveModalTrap(), true, 'UsageDialog 打开时注册焦点圈定');
    const overlay = nodes.find(e => e.type === 'div' && e.props && e.props.className === 'modal-overlay');
    const card = nodes.find(e => e.type === 'div' && e.props && e.props.className === 'modal' && e.props.tabIndex === -1);
    assert.ok(overlay && card, 'UsageDialog overlay 与内层卡片存在');
    assert.equal(overlay.props.role, 'dialog');
    assert.equal(overlay.props['aria-modal'], 'true');

    const closeBtn = nodes.find(e => e.type === 'button' && e.props.children === '关闭');
    closeBtn.props.onClick();
    render();
    assert.equal(ft.hasActiveModalTrap(), false, 'UsageDialog 关闭卸载后焦点圈定释放');
    resetAppHarness();
});

test('P2复审①② 弹窗内焦点滚动计算与闭合 details 保留 summary 键盘可达', () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));
    assert.equal(typeof ft.nextModalScrollTop, 'function', '需提供 nextModalScrollTop 纯函数');

    // 视口容器 0..600：下方不可见控件向下滚，上方不可见控件向上滚，已可见不动，最小不小于 0
    const cRect = { top: 0, bottom: 600 };
    assert.ok(ft.nextModalScrollTop(cRect, { top: 800, bottom: 832 }, 0, 8) > 200, '底部溢出增加 scrollTop');
    assert.ok(ft.nextModalScrollTop(cRect, { top: -40, bottom: -8 }, 300, 8) < 300, '顶部溢出减少 scrollTop');
    assert.equal(ft.nextModalScrollTop(cRect, { top: 100, bottom: 132 }, 120, 8), 120, '已可见不改 scrollTop');
    assert.equal(ft.nextModalScrollTop(cRect, { top: -30, bottom: 0 }, 10, 8), 0, 'scrollTop 不小于 0');

    // 闭合 details：summary 可聚焦，折叠正文 input 不可聚焦；展开后正文进入序列，收起后退出
    const state = { open: false };
    const detailsObj = {};
    const summaryEl = {
        tagName: 'SUMMARY', isConnected: true, focusOpts: [], focus(o) { this.focusOpts.push(o); },
        getClientRects: () => [1], checkVisibility: () => true, getAttribute: () => null,
        closest(sel) {
            if (sel === 'summary') return this;
            if (sel === 'details:not([open])') return state.open ? null : detailsObj;
            return null;
        },
    };
    detailsObj.summary = summaryEl;
    const bodyInput = {
        tagName: 'INPUT', isConnected: true, focusOpts: [], focus(o) { this.focusOpts.push(o); },
        getClientRects: () => [1], checkVisibility: () => true, getAttribute: () => null,
        closest(sel) {
            if (sel === 'summary') return null;
            if (sel === 'details:not([open])') return state.open ? null : detailsObj;
            return null;
        },
    };
    summaryEl.parentElement = detailsObj;
    bodyInput.parentElement = detailsObj;

    const container = {
        items: [summaryEl, bodyInput], querySelectorAll: () => [summaryEl, bodyInput],
        scrollTop: 0, getBoundingClientRect: () => ({ top: 0, bottom: 600 }),
        focus() {},
    };
    assert.deepEqual(ft.getFocusableElements(container), [summaryEl], '闭合 details 只保留 summary');

    // Tab 到 summary（模拟当前焦点在 summary 后一位需先扩列表）验证 handleModalTrapKeyDown 内部滚动目标
    bodyInput.getBoundingClientRect = () => ({ top: 800, bottom: 832 });
    summaryEl.getBoundingClientRect = () => ({ top: 40, bottom: 64 });
    state.open = true;
    assert.deepEqual(ft.getFocusableElements(container), [summaryEl, bodyInput], '展开后正文控件进入焦点序列');
    const ev = { key: 'Tab', shiftKey: false, defaultPrevented: false, target: summaryEl, preventDefault() { this.defaultPrevented = true; } };
    ft.handleModalTrapKeyDown(ev, container, () => {}, summaryEl);
    assert.equal(bodyInput.focusOpts.at(-1)?.preventScroll, true, '弹窗内聚焦 preventScroll 防滚主页面');
    assert.ok(container.scrollTop > 0, '弹窗内 Tab 到下方控件时弹窗自身 scrollTop 增加使目标可见');

    state.open = false;
    assert.deepEqual(ft.getFocusableElements(container), [summaryEl], '收起后正文控件退出序列而 summary 保留');
});

test('P2复审③ 嵌套焦点圈定注册与恢复目标回退：外层在内层关闭后仍活动，disabled/Body 原目标不硬聚焦', async () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));
    assert.equal(typeof ft.resolveModalRestoreTarget, 'function', '需提供恢复目标解析纯函数');
    const body = { tagName: 'BODY' };
    const makeFocusable = (extra = {}) => ({ isConnected: true, disabled: false, focus() {}, ...extra });

    const prevBtn = makeFocusable();
    const fbBtn = makeFocusable();
    assert.equal(ft.resolveModalRestoreTarget(prevBtn, fbBtn, body), prevBtn, '原触发按钮可用时优先恢复');
    assert.equal(ft.resolveModalRestoreTarget(makeFocusable({ disabled: true }), fbBtn, body), fbBtn, '原按钮 disabled 时回退 editor 内可用控件');
    assert.equal(ft.resolveModalRestoreTarget(body, fbBtn, body), fbBtn, '请求期原按钮 blur 到 BODY 时回退可用控件');
    assert.equal(ft.resolveModalRestoreTarget(null, null, body), null, '无可用目标返回 null 不硬聚焦');

    resetAppHarness();
    let setInnerOpen = null;
    function InnerTrap() {
        ft.useModalFocusTrap(() => {});
        return jsx.jsx('div', { className: 'inner-probe' });
    }
    function Pair() {
        const [innerOpen, setOpen] = mocks.react.useState(true);
        setInnerOpen = setOpen;
        return jsx.jsx('div', { className: 'outer-probe', children: innerOpen ? jsx.jsx(InnerTrap, {}) : null });
    }
    function OuterWithHook() {
        ft.useModalFocusTrap(() => {});
        return jsx.jsx(Pair, {});
    }
    await renderElement(() => jsx.jsx(OuterWithHook, {}));
    assert.equal(ft.activeModalTrapCount(), 2, '内外两层 trap 同时注册');
    setInnerOpen(false);
    render();
    assert.equal(ft.activeModalTrapCount(), 1, '内层 picker 卸载只清理内层 token，外层 editor trap 仍活动');
    assert.equal(ft.hasActiveModalTrap(), true);
    resetAppHarness();
    assert.equal(ft.activeModalTrapCount(), 0, '全部卸载后注册清零');
});

test('P2复审补口 嵌套滚动：从内向外依次校正列表与弹窗 scrollTop、只滚必要层且不滚 trap 外祖先', () => {
    const ft = loadTsModule(path.join(__dirname, 'focusTrap.ts'));

    function makeFixture(listOffset) {
        const state = { modalScroll: 0, listScroll: 0, wrapperWrites: 0, outerWrites: 0 };
        const modalRect = { top: 32, bottom: 608 };
        const outerWorkspace = {
            get scrollTop() { return state.outerWrites; },
            set scrollTop(v) { state.outerWrites += 1; throw new Error('不得写 trap 外主工作区 scrollTop: ' + v); },
            getBoundingClientRect: () => ({ top: 0, bottom: 640 }),
        };
        const modalBox = {
            scrollHeight: 980, clientHeight: 576,
            get scrollTop() { return state.modalScroll; },
            set scrollTop(v) { state.modalScroll = v; },
            getBoundingClientRect: () => modalRect,
            parentElement: outerWorkspace,
            querySelectorAll: () => [],
            focus() {},
        };
        const listBox = {
            scrollHeight: 1320, clientHeight: 360,
            get scrollTop() { return state.listScroll; },
            set scrollTop(v) { state.listScroll = v; },
            getBoundingClientRect: () => ({ top: modalRect.top + listOffset - state.modalScroll, bottom: modalRect.top + listOffset - state.modalScroll + 360 }),
            parentElement: modalBox,
        };
        const nonScrollWrapper = {
            scrollHeight: 40, clientHeight: 40,
            get scrollTop() { return 0; },
            set scrollTop(v) { state.wrapperWrites += 1; throw new Error('非滚动包装层不得写 scrollTop: ' + v); },
            getBoundingClientRect: () => listBox.getBoundingClientRect(),
            parentElement: listBox,
        };
        const makeTargetAt = (index) => ({
            isConnected: true, focusOpts: [],
            focus(opts) { this.focusOpts.push(opts); },
            getBoundingClientRect: () => {
                const top = listBox.getBoundingClientRect().top + index * 44 - state.listScroll;
                return { top, bottom: top + 32 };
            },
            parentElement: nonScrollWrapper,
        });
        const assertInsideBoth = (target, label) => {
            const tr = target.getBoundingClientRect();
            const lr = listBox.getBoundingClientRect();
            const mr = modalBox.getBoundingClientRect();
            assert.ok(tr.top >= lr.top - 0.5 && tr.bottom <= lr.bottom + 0.5, label + ' 同时在 .picker-list 可视区内: ' + JSON.stringify({ tr, lr }));
            assert.ok(tr.top >= mr.top - 0.5 && tr.bottom <= mr.bottom + 0.5, label + ' 同时在 .modal 可视区内: ' + JSON.stringify({ tr, mr }));
        };
        return { state, modalBox, listBox, makeTargetAt, assertInsideBoth };
    }

    // 情形 1：列表整体已在弹窗可视区内 → 只滚内层列表，外层无必要不乱滚
    const a = makeFixture(120); // list 视口初始 152..512，在 modal 32..608 内
    const deepA = a.makeTargetAt(26);
    ft.focusInModal(a.modalBox, deepA);
    assert.ok(a.state.listScroll > 0, '内层 .picker-list scrollTop 实际增加');
    assert.equal(a.state.modalScroll, 0, '列表本身已在弹窗内时外层弹窗不额外乱滚');
    a.assertInsideBoth(deepA, '情形1深部目标');
    assert.equal(a.state.wrapperWrites, 0);
    assert.equal(a.state.outerWrites, 0, 'trap 外主工作区 scrollTop 未被触碰');

    // 情形 2：列表部分越出弹窗下沿且弹窗也可滚 → 先内后外两层都调整且最终同时在两层可视区
    const b = makeFixture(380); // list 视口初始 412..772，底部超出 modal 底 608
    const deepB = b.makeTargetAt(26);
    ft.focusInModal(b.modalBox, deepB);
    assert.ok(b.state.listScroll > 0, '情形2内层 listScroll 调整');
    assert.ok(b.state.modalScroll > 0, '情形2必要的外层 modalScroll 同步调整');
    b.assertInsideBoth(deepB, '情形2深部目标');
    assert.equal(b.state.wrapperWrites, 0);
    assert.equal(b.state.outerWrites, 0);

    // 情形 3：弹窗已向下滚动、列表偏上 → 回顶部目标时内层与外层均向上减 scrollTop
    b.state.modalScroll = 400;
    b.state.listScroll = 900;
    const prevList = b.state.listScroll;
    const prevModal = b.state.modalScroll;
    const topB = b.makeTargetAt(0);
    ft.focusInModal(b.modalBox, topB);
    assert.ok(b.state.listScroll < prevList, '向上回跳内层 listScroll 减少');
    assert.ok(b.state.modalScroll < prevModal, '向上回跳外层 modalScroll 减少');
    b.assertInsideBoth(topB, '情形3顶部目标');
    assert.equal(b.state.outerWrites, 0);

    assert.equal(ft.nextModalScrollTop({ top: 0, bottom: 300 }, { top: 500, bottom: 530 }, 0, 8, 50), 50, 'maxScrollTop 上限钳制生效');
});

function makeDeferred() {
    let resolve, reject;
    const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
}
async function flushTimers(ms = 15) {
    render();
    await new Promise(r => setTimeout(r, ms));
    render();
    await new Promise(r => setTimeout(r, 5));
    render();
}
const textOf = (v) => [].concat(v ?? []).map(x => { if (x === null || x === undefined || typeof x === 'boolean') return ''; if (typeof x === 'object' && 'props' in x) return textOf(x.props.children); return String(x); }).join('');
const logTitles = () => nodes.filter(e => e.type === 'div' && e.props.className === 'repair-task-name').map(e => textOf(e.props.children));
const logRec = (i, over = {}) => ({
    threadId: `tid-${i}`,
    title: `记录${String(i).padStart(2, '0')}`,
    project: '项目组P',
    projectSource: 'assignment',
    kinds: { model: true },
    outcome: 'done',
    details: [],
    executedAt: `2026-01-01 12:00:${String(59 - i).padStart(2, '0')}`,
    ...over,
});
const findLoadMoreBtn = () => nodes.find(e => e.type === 'button' && [].concat(e.props.children).join('').includes('加载更多'));

test('列表驱动无限滚动：首屏仅一批立即显示且不自动拉后续；onLoadMore 单批在飞去重、viewId 复用、顺序无重复', async () => {
    resetAppHarness();
    const all = Array.from({ length: 21 }, (_, i) => logRec(i));
    const requests = [];
    const byStart = {};
    repairHistoryPageMock = (args) => {
        requests.push({ ...args });
        byStart[args.start] = makeDeferred();
        return byStart[args.start].promise;
    };
    render();
    await tick();
    navigate('记录');
    render();
    assert.equal(requests.length, 1, '首屏只发一次首批请求');
    assert.deepEqual(requests[0], { start: 0, limit: 8 }, '首屏小批量 8 条');

    byStart[0].resolve({ records: all.slice(0, 8), viewId: 42, nextStart: 8, total: 21 });
    await flushTimers(40);
    assert.equal(logTitles().length, 8, '首批 8 条立即显示');
    assert.equal(requests.length, 1, '未触发哨兵/加载更多时绝不自动拉完后续历史');
    assert.ok(findLoadMoreBtn(), '无 IntersectionObserver 环境提供显式加载更多兜底按钮');

    // 连续触发两次加载更多：只允许 1 个在途请求
    findLoadMoreBtn().props.onClick();
    render();
    findLoadMoreBtn().props.onClick();
    await flushTimers(15);
    assert.equal(requests.length, 2, '重复触发加载更多被单在途门禁去重');
    assert.deepEqual(requests[1], { viewId: 42, start: 8, limit: 8 }, '复用 viewId 与游标 start=8');
    byStart[8].resolve({ records: all.slice(8, 16), viewId: 42, nextStart: 16, total: 21 });
    await flushTimers(20);
    assert.equal(logTitles().length, 16, '第二批自然追加到现有列表');

    findLoadMoreBtn().props.onClick();
    await flushTimers(15);
    assert.equal(requests.length, 3);
    assert.deepEqual(requests[2], { viewId: 42, start: 16, limit: 8 });
    byStart[16].resolve({ records: all.slice(16, 21), viewId: 42, nextStart: null, total: 21 });
    await flushTimers(20);
    assert.deepEqual(logTitles(), all.map(r => r.title), '全部加载后顺序无重复');
    assert.equal(findLoadMoreBtn(), undefined, 'hasMore=false 后加载更多消失');
    assert.equal(callArgs('get_repair_history').length, 0, '旧全量接口零调用');
    resetAppHarness();
});

test('列表驱动无限滚动：搜索激活后台顺序补齐快照且不阻塞输入，未补齐不报最终无匹配，命中末批记录', async () => {
    resetAppHarness();
    const all = Array.from({ length: 21 }, (_, i) => logRec(i, i === 20 ? { title: '末批特殊目标' } : {}));
    const requests = [];
    let holdSecondBatch = null;
    repairHistoryPageMock = (args) => {
        requests.push({ ...args });
        if (args.start === 0) return Promise.resolve({ records: all.slice(0, 8), viewId: 43, nextStart: 8, total: 21 });
        if (args.start === 8) {
            holdSecondBatch = makeDeferred();
            return holdSecondBatch.promise;
        }
        return Promise.resolve({ records: all.slice(args.start, args.start + 8), viewId: 43, nextStart: args.start + 8 < all.length ? args.start + 8 : null, total: 21 });
    };
    render();
    await tick();
    navigate('记录');
    await flushTimers(30);
    assert.equal(logTitles().length, 8);
    assert.equal(requests.length, 1, '未搜索前不自动拉后续');

    const searchInput = () => inMain('main', e => e.type === 'input' && typeof e.props.placeholder === 'string' && e.props.placeholder.includes('搜索任务名'));
    searchInput().props.onChange({ target: { value: '末批特殊目标' } });
    render();
    await flushTimers(15);
    assert.ok(holdSecondBatch, '搜索自动触发后台顺序补齐第 2 批');
    assert.doesNotMatch(html, /没有匹配的记录。/, '后台未补齐快照时不显示最终无匹配');
    assert.equal(searchInput().props.value, '末批特殊目标', '搜索输入值保持不被阻塞或清空');

    holdSecondBatch.resolve({ records: all.slice(8, 16), viewId: 43, nextStart: 16, total: 21 });
    await flushTimers(40);
    assert.deepEqual(requests.map(r => r.start), [0, 8, 16], '后台顺序补齐剩余批次 [0,8,16]');
    assert.ok(requests.slice(1).every(r => r.viewId === 43), '补齐过程复用 viewId');
    assert.deepEqual(logTitles(), ['末批特殊目标'], '补齐后按完整快照搜到末批 index=20 的记录');

    // 全部加载后搜索无结果才显示最终无匹配
    searchInput().props.onChange({ target: { value: '真的不存在xyz' } });
    render();
    assert.match(html, /没有匹配的记录。/);
    resetAppHarness();
});

test('列表驱动无限滚动：旧代次追加不覆盖删除刷新与 panel-hidden；加载更多失败保留列表并断点重试、删除下标正确', async () => {
    resetAppHarness();
    const calls = [];
    repairHistoryPageMock = (args) => {
        const d = makeDeferred();
        calls.push({ args, d });
        return d.promise;
    };
    const prevWindow = globalThis.window;
    globalThis.window = { addEventListener: () => {}, removeEventListener: () => {}, confirm: () => true, localStorage: { getItem: () => null, setItem: () => {} } };
    try {
        render();
        await tick();
        navigate('记录');
        render();
        const batch0 = Array.from({ length: 8 }, (_, i) => logRec(i));
        calls[0].d.resolve({ records: batch0, viewId: 10, nextStart: 8, total: 20 });
        await flushTimers(15);
        findLoadMoreBtn().props.onClick();
        await flushTimers(10);
        assert.equal(calls.length, 2);
        const pendingOldMore = calls[1];
        assert.equal(pendingOldMore.args.start, 8);

        // 删除触发新首屏代次，随后旧 loadMore 迟到不得追加
        nodes.find(e => e.type === 'button' && e.props.title === '删除这条记录').props.onClick();
        await flushTimers(15);
        const freshCall = calls.at(-1);
        assert.notEqual(freshCall, pendingOldMore);
        freshCall.d.resolve({ records: [logRec(99, { title: '删除后新首项' })], viewId: 11, nextStart: null, total: 1 });
        await flushTimers(20);
        pendingOldMore.d.resolve({ records: [logRec(8, { title: '旧代次迟到批次' })], viewId: 10, nextStart: 16, total: 20 });
        await flushTimers(20);
        assert.deepEqual(logTitles(), ['删除后新首项'], '旧代次批量追加不污染新列表');

        // panel-hidden 清理在途加载更多
        calls.length = 0;
        navigate('任务');
        navigate('记录');
        render();
        calls[0].d.resolve({ records: batch0, viewId: 20, nextStart: 8, total: 20 });
        await flushTimers(15);
        findLoadMoreBtn().props.onClick();
        await flushTimers(10);
        const beforeHideMore = calls.at(-1);
        events['panel-hidden']?.();
        await flushTimers(20);
        const afterHideFresh = calls.at(-1);
        afterHideFresh.d.resolve({ records: [logRec(50, { title: '面板重开首项' })], viewId: 21, nextStart: null, total: 1 });
        await flushTimers(20);
        beforeHideMore.d.resolve({ records: [logRec(8, { title: '隐藏后迟到批次' })], viewId: 20, nextStart: 16, total: 20 });
        await flushTimers(20);
        assert.deepEqual(logTitles(), ['面板重开首项']);

        // 加载更多失败保留 8 条并可断点重试；成功后筛选第 12 项删除传原始 index=12
        resetAppHarness();
        globalThis.window = { addEventListener: () => {}, removeEventListener: () => {}, confirm: () => true, localStorage: { getItem: () => null, setItem: () => {} } };
        const c2 = [];
        const mkPage = (s) => ({ records: Array.from({ length: 8 }, (_, k) => logRec(s + k, { title: '项目甲-条目' + (s + k) })), viewId: 5, nextStart: s + 8 < 20 ? s + 8 : null, total: 20 });
        let failNext = true;
        repairHistoryPageMock = (args) => {
            if (args.start === 0) return Promise.resolve(mkPage(0));
            const d = makeDeferred();
            c2.push({ args, d });
            if (failNext) { failNext = false; setTimeout(() => d.reject(new Error('加载批次失败模拟')), 2); }
            return d.promise;
        };
        render();
        await tick();
        navigate('记录');
        await flushTimers(20);
        findLoadMoreBtn().props.onClick();
        await flushTimers(30);
        assert.equal(logTitles().length, 8, '失败保留已加载首批 8 条');
        assert.match(html, /加载批次失败模拟/);
        // 重试加载
        const retryBtn = nodes.find(e => e.type === 'button' && textOf(e.props.children).includes('重试加载'));
        retryBtn.props.onClick();
        await flushTimers(10);
        assert.deepEqual(c2.at(-1).args, { viewId: 5, start: 8, limit: 8 }, '断点重试从失败游标继续');
        c2.at(-1).d.resolve(mkPage(8));
        await flushTimers(20);
        assert.equal(logTitles().length, 16);

        // 再触发剩余加载（直接自动 resolve 后续）
        repairHistoryPageMock = async (args) => ({ ...mkPage(args.start), records: Array.from({ length: args.start + 8 < 20 ? 8 : 20 - args.start }, (_, k) => logRec(args.start + k, { title: '项目甲-条目' + (args.start + k) })) });
        findLoadMoreBtn().props.onClick();
        await flushTimers(20);
        assert.equal(logTitles().length, 20);

        const searchInput = () => inMain('main', e => e.type === 'input' && typeof e.props.placeholder === 'string' && e.props.placeholder.includes('搜索任务名'));
        searchInput().props.onChange({ target: { value: '项目甲-条目12' } });
        render();
        assert.deepEqual(logTitles(), ['项目甲-条目12']);
        nodes.find(e => e.type === 'button' && e.props.title === '删除这条记录').props.onClick();
        await flushTimers(20);
        assert.deepEqual(callArgs('delete_repair_history_record').at(-1), { index: 12 }, '跨批筛选删除传全量原始下标 12');
    } finally {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
        resetAppHarness();
    }
});

test('列表驱动无限滚动：IntersectionObserver 哨兵接近触发 onLoadMore、非接近不触发、清理函数断开；无 IO 环境按钮兜底', async () => {
    resetAppHarness();
    const mod = loadTsModule(path.join(__dirname, 'pages/RepairLogPage.tsx'));
    const Page = mod.default;
    const { createLogSentinelObserver } = loadTsModule(path.join(__dirname, 'repairLogSentinel.ts'));
    const instances = [];
    class FakeIO {
        constructor(cb, options) {
            this.cb = cb;
            this.options = options;
            this.observed = [];
            this.disconnected = false;
            instances.push(this);
        }
        observe(el) { this.observed.push(el); }
        disconnect() { this.disconnected = true; this.observed = []; }
    }
    const prevIO = globalThis.IntersectionObserver;
    const onLoadMoreCalls = [];
    const stableLoadMore = () => onLoadMoreCalls.push(1);
    try {
        globalThis.IntersectionObserver = FakeIO;
        const fakeEl = { tagName: 'DIV' };
        const cleanup = createLogSentinelObserver(fakeEl, stableLoadMore);
        assert.equal(typeof cleanup, 'function');
        assert.equal(instances.length, 1);
        assert.deepEqual(instances[0].observed, [fakeEl], '观察传入哨兵元素');
        assert.ok(String(instances[0].options?.rootMargin || '').includes('px'), '预取 rootMargin 配置存在');

        instances[0].cb([{ isIntersecting: false }]);
        assert.equal(onLoadMoreCalls.length, 0, '哨兵未接近视口不触发');
        instances[0].cb([{ isIntersecting: true }]);
        assert.equal(onLoadMoreCalls.length, 1, '哨兵接近视口触发 onLoadMore');

        cleanup();
        assert.equal(instances[0].disconnected, true, 'effect cleanup 调用 observer.disconnect');
        assert.equal(createLogSentinelObserver(null, stableLoadMore), null, '无元素返回 null');

        // 无 IO 环境渲染兜底按钮且点击触发 onLoadMore
        globalThis.IntersectionObserver = undefined;
        const rows = Array.from({ length: 8 }, (_, i) => logRec(i));
        await renderElement(() => react.createElement(Page, {
            records: rows, query: '', setQuery: () => {}, onDelete: () => {}, onClear: () => {},
            hasMore: true, loadingMore: false, onLoadMore: stableLoadMore,
        }));
        const btn = nodes.find(e => e.type === 'button' && textOf(e.props.children).includes('加载更多'));
        assert.ok(btn, '无 IO 环境渲染加载更多按钮');
        btn.props.onClick();
        assert.equal(onLoadMoreCalls.length, 2);
    } finally {
        if (prevIO === undefined) delete globalThis.IntersectionObserver;
        else globalThis.IntersectionObserver = prevIO;
        resetAppHarness();
    }
});
