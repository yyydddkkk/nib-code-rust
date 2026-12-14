(() => {
    const entries = JSON.parse(__entries), start = __start, script = __script, log = __log, native = __nativeFileTools, processTools = __nativeProcessTools, backgroundTools=__nativeBackgroundTools,llmTools=__nativeLlmTools;
    delete globalThis.__entries; delete globalThis.__start; delete globalThis.__script; delete globalThis.__log; delete globalThis.__nativeFileTools; delete globalThis.__nativeProcessTools; delete globalThis.__nativeBackgroundTools; delete globalThis.__nativeLlmTools;
    const viewTools = __nativeViewTools, fetchTools = __nativeFetchTools;
    delete globalThis.__nativeViewTools; delete globalThis.__nativeFetchTools;
    const mcpTools = __nativeMcpTools, searchTools = __nativeSearchTools;
    delete globalThis.__nativeMcpTools; delete globalThis.__nativeSearchTools;
    const stringify = JSON.stringify, parse = JSON.parse, str = String, integer = Number.isInteger, NativeDate = Date;
    const equal = (a,b) => {
        if (a === b) return true;
        if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') return false;
        if (Array.isArray(a) !== Array.isArray(b)) return false;
        const keys = Object.keys(a);
        return keys.length === Object.keys(b).length && keys.every(k =>
            Object.prototype.hasOwnProperty.call(b,k) && equal(a[k],b[k]));
    };
    const fmt = x => {
        if (typeof x === 'string') return x;
        try { return stringify(x) ?? str(x); } catch { return str(x); }
    };
    const out = (...args) => log(args.map(fmt).join(' ') + '\n');
    globalThis.console = Object.freeze({log:out,info:out,warn:out,error:out});
    let time = false, random = false, seed = 1;
    function ReplayDate(...args) {
        if (!new.target) { time = true; return new NativeDate(start).toString(); }
        if (!args.length) { time = true; args = [start]; }
        return Reflect.construct(NativeDate,args,new.target);
    }
    ReplayDate.prototype = NativeDate.prototype;
    Object.defineProperty(ReplayDate.prototype, 'constructor', {value:ReplayDate,writable:true,configurable:true});
    ReplayDate.now = () => { time = true; return start; };
    ReplayDate.parse = NativeDate.parse;
    ReplayDate.UTC = NativeDate.UTC;
    globalThis.Date = ReplayDate;
    Math.random = () => { random = true; seed = (Math.imul(seed,1664525)+1013904223)>>>0; return seed/4294967296; };
    const pending = [];
    let index = 0, seq = 0, divergence = null;
    const expected = e => e ? 'name='+e.name+' args='+stringify(e.args) : 'no call';
    const names = new Set(native
        ? ['read','write','edit','glob','grep','sleep', ...(processTools ? ['bash'] : []),
           ...(llmTools ? ['llm','agent'] : []), ...(backgroundTools ? ['wait','stop'] : []),
           ...(viewTools ? ['view'] : []), ...(fetchTools ? ['fetch'] : []),
           ...(mcpTools ? ['mcp','mcp_schema'] : []), ...(searchTools ? ['search'] : [])]
        : ['mcp','mcp_schema','sleep','read','view','edit','write','grep','glob','fetch','search','bash','stop','llm','agent']);
    for (const entry of entries) {
        // These native capabilities come only from metadata, never call rows.
        if (native && ['fetch','mcp','mcp_schema','search'].includes(entry.name)) continue;
        names.add(entry.name);
    }
    const invoke = (name,json) => new Promise((resolve,reject) => {
        const i = index++, actual = parse(json);
        const e = script ? entries.find(e=>e.name===name && equal(e.args,actual)) : entries.find(e=>e.index===i);
        if (!e || e.name!==name || !equal(e.args,actual)) {
            if (!script) divergence ??= 'index '+i+': expected '+expected(e)+'; actual name='+name+' args='+stringify(actual);
            if (script) pending.push({e:null,resolve,reject,name});
            return;
        }
        pending.push({e,resolve,reject,name});
    });
    // Keep the async bridge: host settlement resumes this wrapper before
    // the caller's continuation. Invalid sleeps never acquire a call index.
    const call = async (name,args) => {
        if (name==='sleep' && (!integer(args) || args<0 || args>2147483647))
            throw new Error('sleep: ms must be an integer in 0..2147483647');
        if (native && name==='grep' && args?.pattern instanceof RegExp)
            args={...args,pattern:args.pattern.source,ignore_case:args.ignore_case??args.pattern.ignoreCase};
        return await invoke(name,stringify(args ?? {}));
    };
    const bind = name => {
        // Zig recorded both MCP methods with a name field. Native schema
        // calls instead pass the tool string directly.
        if (name === 'mcp') return (tool, args = {}) =>
            call(name, native ? {tool, arguments:args} : {name:tool, arguments:args});
        if (name === 'mcp_schema' && !native) return tool => call(name, {name:tool});
        return args => call(name,args);
    };
    globalThis.tools = Object.freeze(Object.fromEntries([...names].map(name=>[name,bind(name)])));
    return Object.freeze({
        settle() {
            if ((!script && divergence) || !pending.length) return false;
            const i = script ? 0 : pending.findIndex(p=>p.e.seq===seq);
            if (i<0) {
                divergence ??= 'settlement '+seq+': expected '+expected(entries.find(e=>e.seq===seq))+'; actual '+expected(pending[0].e);
                return false;
            }
            const {e,resolve,reject,name} = pending.splice(i,1)[0];
            seq++;
            if (!e) reject(new Error('not recorded: '+name));
            else {
                const fail = message => reject(new Error(native && name==='sleep' ? message : name+': '+message));
                const payload = e.ok ? e.result : e.error;
                if (payload == null) fail('recorded result unavailable');
                else if (!e.ok) fail(payload);
                else {
                    try { resolve(parse(payload)); }
                    catch (error) {
                        // Only a truncated JSON prefix is a raw string result.
                        if (e.truncated) resolve(payload);
                        else fail(error.message);
                    }
                }
            }
            return true;
        },
        status() {
            if (!script && !divergence) {
                const unused = entries.find(e=>e.index>=index);
                if (unused) divergence = 'index '+unused.index+': expected '+expected(unused)+'; actual no call';
                else if (seq!==entries.length) divergence = 'settlement '+seq+': expected '+expected(entries.find(e=>e.seq===seq))+'; actual no settlement';
            }
            return {divergence, uses_time:time, uses_random:random};
        }
    });
})()
