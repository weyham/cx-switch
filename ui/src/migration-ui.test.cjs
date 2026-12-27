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
                cur[index] = typeof value === 'function' ? value(cur[index]) : value;
            };
            return [cur[index], setState];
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
            if (!cur[index] || deps.some((value, i) => value !== cur[index][i])) effects.push(fn);
            cur[index] = deps;
        },
    },
    '@tauri-apps/api/core': { invoke: async (cmd, args) => {
            calls.push({ cmd, args });
            switch (cmd) {
                case 'get_config': return { config: { entries: {} } };
                case 'get_entry_api_key_statuses': return { statuses: {} };
                case 'get_aggregated_models': return { models: [], multi_agent_note: '' };
                case 'get_compat_report': return null;
                case 'get_status':
                case 'get_runtime_info':
                case 'get_app_info': return {};
                case 'get_balances': return { routes: [] };
                case 'get_auto_repair_queue': return queue;
                case 'scan_unified': return { default_model: 'selected-model', default_provider: target, tasks };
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
                case 'scan_repair_backups': return { totalCount: 0, totalBytes: 0, matchCount: 0, matchBytes: 0, entries: [] };
                case 'list_codex_tasks': return {
                    tasks: inventoryTasks,
                    codex_running: queue.codex_running,
                    default_provider: target,
                    default_model: 'selected-model',
                    registered_providers: [{ id: 'openai', name: 'OpenAI', isActive: target === 'openai' }],
                };
                case 'export_tasks_report': return 'report.json';
                case 'get_migration_target_options': return { targetProvider: args?.targetProvider ?? target, defaultModel: 'selected-model', candidateModels: ['selected-model'], missingKeyWarning: null, sourceNote: '' };
                case 'enqueue_provider_change': return { enqueued: args.threadIds.length, skipped: [] };
                default: throw new Error('Unexpected IPC ' + cmd);
            }
        } },
    '@tauri-apps/api/event': {
        listen: async (key, fn) => {
            events[key] = fn;
            return () => { delete events[key]; };
        },
    },
    'react/jsx-runtime': jsx,
    './App.css': {},
    './UsageDialog': {},
};
// 展开组件以触发 React 回调并检查渲染文本。模拟层不会打开原生窗口。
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
function render() {
    activeSlots = slots;
    hookIndex = 0;
    nodes = [];
    const traverse = (e, pathKey = 'root') => {
        if (Array.isArray(e))
            return react.Children.map(e, (child, i) => traverse(child, `${pathKey}.${i}`));
        if (!react.isValidElement(e))
            return e;
        if (typeof e.type === 'function') {
            const key = `${pathKey}:${e.type.name || 'anon'}:${e.key ?? ''}`;
            const prevSlots = activeSlots;
            const prevIndex = hookIndex;
            let compSlots = fiberSlots.get(key);
            if (!compSlots) {
                compSlots = [];
                fiberSlots.set(key, compSlots);
            }
            activeSlots = compSlots;
            hookIndex = 0;
            const rendered = e.type(e.props);
            activeSlots = prevSlots;
            hookIndex = prevIndex;
            return traverse(rendered, key);
        }
        nodes.push(e);
        return react.cloneElement(e, {}, traverse(e.props.children, pathKey));
    };
    html = ssr(traverse(out.default()));
    effects.splice(0).forEach(fn => fn());
}
function button(label) {
    const match = nodes.find(e => e.type === 'button' && [].concat(e.props.children).join('').includes(label));
    assert.ok(match, 'Missing button ' + label);
    return match.props;
}
const box = id => nodes.find(e => e.type === 'input' && e.props.type === 'checkbox' && e.props['aria-label'] === id)?.props;
const dialog = () => nodes.find(e => e.type === 'dialog');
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
    assert.match(html, /可修复 3/);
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
    // 专项「图片瘦身 (N)」需显式勾选并二次确认后调用 enqueue_image_slim。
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
    assert.match(html, /可修复 1/);
    toggle('全选');
    assert.match(html, /已选 3 \/ 3/);
    const statusSelect = () => nodes.find(e => e.type === 'select' && e.props['aria-label'] === '状态筛选').props;
    statusSelect().onChange({ target: { value: 'healthy' } });
    render();
    await tick();
    assert.match(html, /已选 1 \/ 1/);
    assert.equal(button('更改提供商 (1)').disabled, false);
    assert.equal(button('图片瘦身 (1)').disabled, false);
    assert.equal(button('修复所选').disabled, true);
    button('图片瘦身 (1)').onClick();
    render();
    assert.ok(dialog());
    assert.match(html, /确认历史图片瘦身/);
    await button('确认并排队瘦身').onClick();
    await tick();
    assert.deepEqual(callArgs('enqueue_image_slim'), [{ threadIds: ['inv-healthy'] }]);
    assert.equal(dialog(), undefined);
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
    await tick();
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
    const savedReact = mocks.react;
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
    mocks.react = {
        ...savedReact,
        useState: (init) => [idx < states.length ? states[idx++] : (typeof init === 'function' ? init() : init), () => {}],
        useRef: (init) => ({ current: init }),
        useEffect: () => {},
    };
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
        mocks.react = savedReact;
        moduleCache.delete(modalPath);
    }
});

test('修复与更改结果弹窗展示完整原因、默认筛选失败并支持切换与关闭', () => {
    const modalPath = path.resolve(path.join(__dirname, 'components/RepairResultModal.tsx'));
    const savedReact = mocks.react;
    const renderModal = (summary, overrideFilter, handlers = {}) => {
        const captured = { buttons: [] };
        let usedFilter = null;
        let stateIdx = 0;
        mocks.react = {
            ...savedReact,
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
        };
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
        mocks.react = savedReact;
        moduleCache.delete(modalPath);
    }
});

test('独立设置弹窗展示 4 项左栏标签与更新红点', () => {
    const modalPath = path.resolve(path.join(__dirname, 'components/SettingsModal.tsx'));
    const savedReact = mocks.react;
    mocks.react = {
        ...savedReact,
        useRef: (init) => ({ current: init }),
        useEffect: () => {},
    };
    moduleCache.delete(modalPath);
    try {
        const modal = loadTsModule(modalPath);
        const rendered = ssr(modal.default({
            activeTab: 'about',
            onSelectTab: () => {},
            onClose: () => {},
            updateBadge: { version: '1.2.0', ready: false, manualOnly: false },
            rows: [],
            base: { listen: '127.0.0.1:8788', log_level: 'info', log_file: '', entries: {}, orphan_header: true },
            addr: null,
            saving: false,
            message: null,
            setMessage: () => {},
            runtimeInfo: null,
            runtimeError: null,
            keyStatuses: {},
            aggregatedModels: [],
            multiAgentNote: '',
            onRefreshKeys: () => {},
            onRefreshAggregated: () => {},
            onPersistConfig: async () => null,
            onEditUsage: () => {},
            appInfo: null,
            updateBusy: false,
            updateMessage: null,
            onCheckUpdate: () => {},
            onDownloadUpdate: () => {},
            onInstallUpdate: () => {},
            onOpenExternal: () => {},
            compatReport: null,
            compatBusy: false,
            compatCopied: false,
            onRunCompatCheck: () => {},
            onCopyCompatSummary: () => {},
        }));
        const labels = [...rendered.matchAll(/class="settings-nav-item[^"]*"[^>]*><span>([^<]+)<\/span>/g)].map(m => m[1]);
        assert.deepEqual(labels, ['全局与接入', '上游入口', '兼容自检', '关于与更新']);
        assert.match(rendered, /nav-dot/);
        assert.match(rendered, /<h3>关于与更新<\/h3>/);
    } finally {
        mocks.react = savedReact;
        moduleCache.delete(modalPath);
    }
});
