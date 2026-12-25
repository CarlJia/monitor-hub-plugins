//! 端到端冒烟测试：先 `cargo build` 出真实的 wasm 产物，再用 wasmtime 复刻
//! hub 的 ABI v2 宿主环境（log / now / resp_alloc / http_get / nodes_query /
//! emit_event / data_put / data_get / data_delete / data_list），驱动插件的
//! on_tick / render_page / on_action / on_event。
//!
//! 插件代码不 mock，只 mock 宿主——与生产路径的差别仅在于 http 不走网络、
//! 数据不落 SQLite。
//!
//! 嵌套 cargo build 用独立的 `--target-dir`（target/smoke）：外层 `cargo test`
//! 持有 target/ 的构建锁，共用一个目录会互相等待。

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;

use chrono::{DateTime, NaiveDate};
use wasmtime::{Caller, Config, Engine, Extern, Linker, Memory, Module, Store};

const FUEL_LIMIT: u64 = 4_000_000;
/// 固定"当前时间"：2027-01-15 前后，测试的日期都相对它构造。
const NOW: i64 = 1_800_000_000;
/// 桩宿主给节点派生的 `created_at` 基准（加 id，保证同一 id 稳定、不同 id 不同）。
const DEFAULT_CREATED_AT: i64 = 1_700_000_000;

fn today() -> NaiveDate {
    DateTime::from_timestamp(NOW, 0).unwrap().date_naive()
}

/// 构建产物在同一进程内只编译一次：并行跑的各条测试都调 `build_wasm`，不缓存
/// 就会全部堵在 `target/smoke` 的构建锁上，一遍遍地等同一个结果。
static WASM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

fn build_wasm() -> Vec<u8> {
    WASM.get_or_init(build_wasm_uncached).clone()
}

fn build_wasm_uncached() -> Vec<u8> {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let target_dir = format!("{manifest_dir}/target/smoke");
    let out = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
            &target_dir,
        ])
        .current_dir(manifest_dir)
        .output()
        .expect("cargo build 应能启动");
    assert!(
        out.status.success(),
        "wasm 构建失败：\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(format!(
        "{target_dir}/wasm32-unknown-unknown/release/finance_stats.wasm"
    ))
    .expect("应产出 finance_stats.wasm")
}

fn engine() -> Engine {
    let mut config = Config::new();
    config.consume_fuel(true);
    Engine::new(&config).unwrap()
}

/// 桩宿主的全部状态。
#[derive(Default)]
struct Host {
    /// plugin_data 命名空间（单插件，key → value）。
    data: Mutex<HashMap<String, String>>,
    /// 面板 kv（「渠道配置」弹窗写入的那份，单插件，key → value）。
    kv: Mutex<HashMap<String, String>>,
    /// 收到的 emit_event(name, payload)。
    emitted: Mutex<Vec<(String, String)>>,
    /// 节点列表应答（nodes_query）。
    nodes: Mutex<Vec<(i64, String, bool)>>,
    /// http_get 的应答体；None 表示请求失败（返回 -4）。
    http_body: Mutex<Option<String>>,
    /// 覆盖 http_get 的返回码：Some 时直接返回该码，不看 http_body。
    /// 用来驱动分类表里那些桩宿主本来产不出的码（-5 非 2xx、未登记码等）。
    http_error: Mutex<Option<i32>>,
    /// http_get 的调用次数——用来断言"该拉的拉了、不该拉的一次都没拉"。
    http_calls: Mutex<u32>,
    /// 按 id 覆盖 nodes_query 回的 `created_at`（模拟同一个 id 被复用给另一台机器）。
    created_at: Mutex<HashMap<i64, i64>>,
    /// 覆盖 data_list 的返回码：Some 时直接返回该码（模拟超配额/数据库错误）。
    data_error: Mutex<Option<i32>>,
    /// 覆盖 nodes_query 的返回码：Some 时直接返回该码（模拟查询失败/超预算）。
    nodes_error: Mutex<Option<i32>>,
    /// 最近一次 resp_alloc 拿到的缓冲指针与容量（与生产宿主一致）。
    resp: Mutex<(i32, i32)>,
    logs: Mutex<Vec<(i32, String)>>,
}

// ---- 内存工具 ----

fn read_mem(caller: &mut Caller<'_, Host>, ptr: i32, len: i32) -> Option<Vec<u8>> {
    if ptr <= 0 || len < 0 {
        return None;
    }
    let mem = caller.get_export("memory")?.into_memory()?;
    let data = mem.data(&*caller);
    let start = ptr as usize;
    let end = start.checked_add(len as usize)?;
    Some(data.get(start..end)?.to_vec())
}

fn read_text(caller: &mut Caller<'_, Host>, ptr: i32, len: i32) -> Option<String> {
    String::from_utf8(read_mem(caller, ptr, len)?).ok()
}

fn write_mem(caller: &mut Caller<'_, Host>, ptr: i32, bytes: &[u8]) -> bool {
    if ptr <= 0 {
        return false;
    }
    let Some(mem) = caller.get_export("memory").and_then(Extern::into_memory) else {
        return false;
    };
    let start = ptr as usize;
    let Some(end) = start.checked_add(bytes.len()) else {
        return false;
    };
    let data = mem.data_mut(&mut *caller);
    let Some(target) = data.get_mut(start..end) else {
        return false;
    };
    target.copy_from_slice(bytes);
    true
}

fn instantiate(engine: &Engine, wasm: &[u8], host: Host) -> (Store<Host>, wasmtime::Instance) {
    let module = Module::new(engine, wasm).expect("wasm 应能编译");
    let mut store = Store::new(engine, host);
    store.set_fuel(FUEL_LIMIT).unwrap();
    let mut linker: Linker<Host> = Linker::new(engine);

    linker
        .func_wrap(
            "host",
            "log",
            |mut caller: Caller<'_, Host>, level: i32, ptr: i32, len: i32| {
                let text = read_text(&mut caller, ptr, len).unwrap_or_default();
                caller.data().logs.lock().unwrap().push((level, text));
            },
        )
        .unwrap();
    linker.func_wrap("host", "now", || -> i64 { NOW }).unwrap();

    // kv_get：面板「渠道配置」弹窗写进来的值（插件自己的命名空间，桩里就是一张表）。
    linker
        .func_wrap(
            "host",
            "kv_get",
            |mut caller: Caller<'_, Host>, kp: i32, kl: i32, out_ptr: i32, out_cap: i32| -> i32 {
                let Some(key) = read_text(&mut caller, kp, kl) else {
                    return -1;
                };
                let value = caller.data().kv.lock().unwrap().get(&key).cloned();
                let Some(value) = value else { return 0 };
                let n = value.len().min(out_cap.max(0) as usize);
                if out_ptr > 0 && n > 0 && !write_mem(&mut caller, out_ptr, &value.as_bytes()[..n])
                {
                    return -1;
                }
                n as i32
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "resp_alloc",
            |mut caller: Caller<'_, Host>, cap: i32| -> i32 {
                if cap <= 0 {
                    return -1;
                }
                let Some(func) = caller.get_export("__alloc").and_then(Extern::into_func) else {
                    return -1;
                };
                let Ok(typed) = func.typed::<(i32,), i32>(&caller) else {
                    return -1;
                };
                let ptr = typed.call(&mut caller, (cap,)).unwrap_or(-1);
                if ptr > 0 {
                    *caller.data().resp.lock().unwrap() = (ptr, cap);
                }
                ptr
            },
        )
        .unwrap();

    // http_get：把桩应答写回 resp 缓冲；http_body 为 None 时返回 -4（网络失败）。
    linker
        .func_wrap(
            "host",
            "http_get",
            |mut caller: Caller<'_, Host>,
             url_ptr: i32,
             url_len: i32,
             resp_ptr: i32,
             resp_cap: i32|
             -> i32 {
                let Some(url) = read_text(&mut caller, url_ptr, url_len) else {
                    return -1;
                };
                *caller.data().http_calls.lock().unwrap() += 1;
                if !url.starts_with("https://") {
                    return -2;
                }
                // 指定的错误码优先于应答体：-5（非 2xx）这类码要看宿主的状态
                // 分支，桩宿主用一个响应体表达不了。
                let overridden = *caller.data().http_error.lock().unwrap();
                if let Some(code) = overridden {
                    return code;
                }
                let body = caller.data().http_body.lock().unwrap().clone();
                let Some(body) = body else { return -4 };
                let n = body.len().min(resp_cap.max(0) as usize);
                if resp_ptr > 0 && n > 0 && !write_mem(&mut caller, resp_ptr, &body.as_bytes()[..n])
                {
                    return -1;
                }
                n as i32
            },
        )
        .unwrap();

    // nodes_query：返回 [{id,name,online,created_at}]。created_at 默认按 id 派生
    // 一个稳定值（同一 id 每次相同），需要模拟「id 被复用给另一台机器」的用例
    // 用 `set_created_at` 覆盖它。
    linker
        .func_wrap(
            "host",
            "nodes_query",
            |mut caller: Caller<'_, Host>, out_ptr: i32, out_cap: i32| -> i32 {
                if let Some(code) = *caller.data().nodes_error.lock().unwrap() {
                    return code;
                }
                let overrides = caller.data().created_at.lock().unwrap().clone();
                let arr: Vec<serde_json::Value> = caller
                .data()
                .nodes
                .lock()
                .unwrap()
                .iter()
                .map(|(id, name, online)| {
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "online": online,
                        "created_at": overrides.get(id).copied().unwrap_or(DEFAULT_CREATED_AT + id),
                    })
                })
                .collect();
                let bytes = serde_json::to_vec(&arr).unwrap();
                // 与真宿主一致：放不下报 -6，不截断（截断的 JSON 在插件侧会让
                // 查询"成功"却拿到空列表，进而误删记录）。
                if bytes.len() > out_cap.max(0) as usize {
                    return -6;
                }
                let n = bytes.len();
                if out_ptr > 0 && n > 0 && !write_mem(&mut caller, out_ptr, &bytes[..n]) {
                    return -1;
                }
                n as i32
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "emit_event",
            |mut caller: Caller<'_, Host>, np: i32, nl: i32, pp: i32, pl: i32| -> i32 {
                let Some(name) = read_text(&mut caller, np, nl) else {
                    return -1;
                };
                let Some(payload) = read_text(&mut caller, pp, pl) else {
                    return -1;
                };
                caller.data().emitted.lock().unwrap().push((name, payload));
                0
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "data_put",
            |mut caller: Caller<'_, Host>, kp: i32, kl: i32, vp: i32, vl: i32| -> i32 {
                let Some(key) = read_text(&mut caller, kp, kl) else {
                    return -1;
                };
                let Some(val) = read_text(&mut caller, vp, vl) else {
                    return -1;
                };
                caller.data().data.lock().unwrap().insert(key, val);
                0
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "data_get",
            |mut caller: Caller<'_, Host>, kp: i32, kl: i32, out_ptr: i32, out_cap: i32| -> i32 {
                let Some(key) = read_text(&mut caller, kp, kl) else {
                    return -1;
                };
                let value = caller.data().data.lock().unwrap().get(&key).cloned();
                let Some(value) = value else { return 0 };
                let n = value.len().min(out_cap.max(0) as usize);
                if out_ptr > 0 && n > 0 && !write_mem(&mut caller, out_ptr, &value.as_bytes()[..n])
                {
                    return -1;
                }
                n as i32
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "data_delete",
            |mut caller: Caller<'_, Host>, kp: i32, kl: i32| -> i32 {
                let Some(key) = read_text(&mut caller, kp, kl) else {
                    return -1;
                };
                caller.data().data.lock().unwrap().remove(&key);
                0
            },
        )
        .unwrap();

    linker
        .func_wrap(
            "host",
            "data_list",
            |mut caller: Caller<'_, Host>, pp: i32, pl: i32, out_ptr: i32, out_cap: i32| -> i32 {
                if let Some(code) = *caller.data().data_error.lock().unwrap() {
                    return code;
                }
                let Some(prefix) = read_text(&mut caller, pp, pl) else {
                    return -1;
                };
                let mut rows: Vec<serde_json::Value> = caller
                    .data()
                    .data
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.starts_with(&prefix))
                    .map(|(k, v)| serde_json::json!({"key": k, "data": v}))
                    .collect();
                rows.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
                let bytes = serde_json::to_vec(&rows).unwrap();
                // 与真宿主一致：放不下就报 -6（ERR_QUOTA），**不截断**——截断的
                // JSON 在插件侧会退化成"空列表"，而空列表会让对账把记录全改写成
                // 空白。桩必须能表达这条路径，插件才测得出来。
                if bytes.len() > out_cap.max(0) as usize {
                    return -6;
                }
                let n = bytes.len();
                if out_ptr > 0 && n > 0 && !write_mem(&mut caller, out_ptr, &bytes[..n]) {
                    return -1;
                }
                n as i32
            },
        )
        .unwrap();

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("应满足导出契约并实例化");
    (store, instance)
}

/// 调一个无参导出（on_tick）。
fn call_unit(store: &mut Store<Host>, instance: &wasmtime::Instance, name: &str) -> i32 {
    let f = instance
        .get_typed_func::<(), i32>(&mut *store, name)
        .unwrap();
    f.call(&mut *store, ()).unwrap()
}

/// 把 `input` 经 __alloc 写进插件内存，调一个 (ptr,len)->i32 导出，返回它的原始
/// 返回码。
fn call_export(
    store: &mut Store<Host>,
    instance: &wasmtime::Instance,
    name: &str,
    input: &str,
) -> i32 {
    let alloc = instance
        .get_typed_func::<(i32,), i32>(&mut *store, "__alloc")
        .unwrap();
    let f = instance
        .get_typed_func::<(i32, i32), i32>(&mut *store, name)
        .unwrap();
    let mem: Memory = instance.get_memory(&mut *store, "memory").unwrap();
    let bytes = input.as_bytes();
    let ptr = alloc
        .call(&mut *store, (bytes.len().max(1) as i32,))
        .unwrap();
    mem.data_mut(&mut *store)[ptr as usize..ptr as usize + bytes.len()].copy_from_slice(bytes);
    f.call(&mut *store, (ptr, bytes.len() as i32)).unwrap()
}

/// 调一个 (ptr,len)->i32 导出（render_page / on_action），返回写回 resp 缓冲的
/// JSON 文本。
fn call_json(
    store: &mut Store<Host>,
    instance: &wasmtime::Instance,
    name: &str,
    input: &str,
) -> String {
    let n = call_export(store, instance, name, input);
    assert!(n >= 0, "{name} 返回错误码 {n}");
    // 响应写在插件最近一次 resp_alloc 记下的缓冲里（与生产宿主同约定）。
    let (resp_ptr, resp_cap) = *store.data().resp.lock().unwrap();
    assert!(resp_ptr > 0, "{name} 未调用 resp_alloc");
    let len = (n as usize).min(resp_cap.max(0) as usize);
    let mem: Memory = instance.get_memory(&mut *store, "memory").unwrap();
    let data = mem.data(&*store);
    String::from_utf8_lossy(&data[resp_ptr as usize..resp_ptr as usize + len]).into_owned()
}

/// 拉一次 tick，并返回 emitted 的新增数量。
fn tick(store: &mut Store<Host>, instance: &wasmtime::Instance) -> Vec<String> {
    let before = store.data().emitted.lock().unwrap().len();
    call_unit(store, instance, "on_tick");
    store.data().emitted.lock().unwrap()[before..]
        .iter()
        .map(|(n, _)| n.clone())
        .collect()
}

fn fx_json(base: &str) -> String {
    format!(
        r#"{{"amount":1.0,"base":"{base}","date":"2027-01-15","rates":{{"USD":0.14,"CNY":1.0,"EUR":0.13}}}}"#
    )
}

/// 与插件 `fmt_ts` 同格式的时间文案。
fn ts(secs: i64) -> String {
    DateTime::from_timestamp(secs, 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M UTC")
        .to_string()
}

/// 直接塞进 plugin_data 的汇率缓存记录（`fx_json` 是 http 应答体，字段不同）。
fn fx_record(base: &str, fetched_at: i64) -> String {
    serde_json::json!({
        "base": base,
        "rates": {"USD": 0.14, "CNY": 1.0, "EUR": 0.13},
        "fetched_at": fetched_at,
    })
    .to_string()
}

/// 直接塞进 plugin_data 的拉取失败记录。
fn fx_status_record(reason: &str, attempted_at: i64) -> String {
    serde_json::json!({ "reason": reason, "attempted_at": attempted_at }).to_string()
}

/// http_get 的调用次数。
fn http_calls(store: &Store<Host>) -> u32 {
    *store.data().http_calls.lock().unwrap()
}

/// 页面里全部 notice 块的文本。
fn notice_texts(page: &serde_json::Value) -> Vec<String> {
    page["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "notice")
        .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// 造一个 seed 插件数据记录的辅助：直接往桩宿主的数据表里塞。
fn seed(store: &Store<Host>, key: &str, value: &str) {
    store
        .data()
        .data
        .lock()
        .unwrap()
        .insert(key.to_owned(), value.to_owned());
}

/// 往面板 kv（「渠道配置」弹窗）里塞一个值——与 `seed` 是两张不同的表。
fn seed_kv(store: &Store<Host>, key: &str, value: &str) {
    store
        .data()
        .kv
        .lock()
        .unwrap()
        .insert(key.to_owned(), value.to_owned());
}

/// 覆盖某个 id 的 `created_at`——模拟「该 id 已被复用给另一台机器」。
fn set_created_at(store: &Store<Host>, id: i64, created_at: i64) {
    store
        .data()
        .created_at
        .lock()
        .unwrap()
        .insert(id, created_at);
}

/// 声明宿主那边的节点表：对账要求插件里的记录与宿主节点一一对应，
/// 宿主没有的 id 会被当成「节点已删除」清掉，所以塞节点记录的用例都要先声明。
fn declare_host_nodes(host: &Host, nodes: &[(i64, &str)]) {
    host.nodes.lock().unwrap().extend(
        nodes
            .iter()
            .map(|(id, name)| (*id, (*name).to_owned(), false)),
    );
}

/// 把一条事件 JSON 派给插件的 `on_event`（它不写 resp 缓冲，返回值恒为 0）。
fn dispatch_event(store: &mut Store<Host>, instance: &wasmtime::Instance, json: &str) {
    assert_eq!(
        call_export(store, instance, "on_event", json),
        0,
        "on_event 应返回 0"
    );
}

/// 宿主发的 `node_added` 事件载荷（字段名与宿主 `Event::NodeAdded` 的序列化一致）。
fn node_added_event(id: i64, name: &str, created_at: i64) -> String {
    serde_json::json!({"type": "node_added", "node_id": id, "name": name, "created_at": created_at})
        .to_string()
}

/// 宿主发的 `node_deleted` 事件载荷。
fn node_deleted_event(id: i64, created_at: i64) -> String {
    serde_json::json!({"type": "node_deleted", "node_id": id, "created_at": created_at}).to_string()
}

fn node_record(
    name: &str,
    price: f64,
    currency: &str,
    cycle: &str,
    expires: Option<&str>,
) -> String {
    serde_json::json!({
        "name": name, "price": price, "currency": currency,
        "billing_cycle": cycle, "expires_at": expires, "purchased_at": null,
    })
    .to_string()
}

/// 带宿主身份的节点记录（`host_created_at` 已填）——与宿主当前节点表相符的那种。
fn node_record_owned(
    name: &str,
    price: f64,
    currency: &str,
    cycle: &str,
    expires: Option<&str>,
    created_at: i64,
) -> String {
    let mut v: serde_json::Value =
        serde_json::from_str(&node_record(name, price, currency, cycle, expires)).unwrap();
    v["host_created_at"] = serde_json::json!(created_at);
    v.to_string()
}

/// 页面里的 form 块。
fn form_block(page: &serde_json::Value) -> &serde_json::Value {
    page["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "form")
        .expect("页面应有 form 块")
}

/// 按字段名取一条字段声明。
fn field_of<'a>(form: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    form["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == name)
        .unwrap_or_else(|| panic!("表单应有字段 {name}：{form}"))
}

/// 页面里的 stat 块。
fn stat_block(page: &serde_json::Value) -> &serde_json::Value {
    page["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "stat")
        .unwrap_or_else(|| panic!("页面应有 stat 块：{page}"))
}

/// stat 块里某一格的 `value` 文本（按中文标签定位，不按下标——格子顺序是
/// 界面的一部分，会变）。
fn stat_value<'a>(page: &'a serde_json::Value, label: &str) -> &'a str {
    let stats = stat_block(page);
    let item = stats["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["label"] == label)
        .unwrap_or_else(|| panic!("统计块应有「{label}」这一格：{stats}"));
    item["value"]
        .as_str()
        .unwrap_or_else(|| panic!("「{label}」应是数值格：{item}"))
}

/// 统计格里的金额数字：值形如「¥123.45」（符号由插件拼好），取数字部分。
fn stat_amount(page: &serde_json::Value, label: &str) -> f64 {
    let text = stat_value(page, label);
    let start = text
        .find(|c: char| c.is_ascii_digit() || c == '-')
        .unwrap_or_else(|| panic!("「{label}」的值应含数字：{text}"));
    text[start..]
        .parse::<f64>()
        .unwrap_or_else(|e| panic!("「{label}」的金额解析失败（{text}）：{e}"))
}

/// stat 块第一格里的下拉控件（展示币种）。
fn stat_control(page: &serde_json::Value) -> &serde_json::Value {
    &stat_block(page)["items"].as_array().unwrap()[0]["select"]
}

/// 币种选项的 (value, label)，用来查「展示成什么、提交什么」。
fn option_pairs(options: &serde_json::Value) -> Vec<(&str, &str)> {
    options
        .as_array()
        .unwrap_or_else(|| panic!("选项应是数组：{options}"))
        .iter()
        .map(|o| {
            (
                o["value"]
                    .as_str()
                    .unwrap_or_else(|| panic!("选项应带 value：{o}")),
                o["label"]
                    .as_str()
                    .unwrap_or_else(|| panic!("选项应带 label：{o}")),
            )
        })
        .collect()
}

/// (kind, text)，响应没带 toast 时 panic。
fn toast_of(resp: &serde_json::Value) -> (String, String) {
    let toast = resp
        .get("toast")
        .unwrap_or_else(|| panic!("响应应带 toast：{resp}"));
    (
        toast["kind"].as_str().unwrap_or_default().to_owned(),
        toast["text"]
            .as_str()
            .unwrap_or_else(|| panic!("toast 应带文案：{toast}"))
            .to_owned(),
    )
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

/// 每轮 tick 都与宿主节点表对账：缺记录的补建，已有记录（操作员填的价格）不被覆盖。
#[test]
fn tick_reconciles_nodes_without_overwriting_edits() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes
        .lock()
        .unwrap()
        .extend([(1, "edge-1".into(), true), (2, "edge-2".into(), false)]);
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    tick(&mut store, &instance);
    let data = store.data().data.lock().unwrap().clone();
    assert!(data.contains_key("node:1"), "对账应建 node:1");
    assert!(data.contains_key("node:2"));
    assert!(data.contains_key("fx"), "汇率缓存已写");
    // 建的是空白记录：价格 0、周期默认年付，并带上宿主身份。
    let created: serde_json::Value = serde_json::from_str(&data["node:1"]).unwrap();
    assert_eq!(
        created["price"], 0.0,
        "对账建出的记录价格从 0 起：{created}"
    );
    assert_eq!(
        created["billing_cycle"], "yearly",
        "默认周期是年付：{created}"
    );
    assert_eq!(
        created["host_created_at"],
        DEFAULT_CREATED_AT + 1,
        "记录要带上宿主身份：{created}"
    );

    // 手工改一条，再 tick 不应被覆盖。
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 42.0, "USD", "monthly", None),
    );
    tick(&mut store, &instance);
    assert!(
        store.data().data.lock().unwrap()["node:1"].contains("42"),
        "对账不覆盖已有记录"
    );
}

/// 启用后新加的节点：下一轮 tick 要补建财务记录，页面也要列出它，
/// 同时已有的（可能已被编辑过的）记录不能被覆盖。
#[test]
fn nodes_added_after_first_sync_get_records_and_show_on_page() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((1, "edge-1".into(), true));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    tick(&mut store, &instance); // 首轮：建出 node:1
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 42.0, "USD", "monthly", None),
    );

    // hub 上新增一台机器
    store
        .data()
        .nodes
        .lock()
        .unwrap()
        .push((2, "edge-2".into(), false));

    tick(&mut store, &instance);
    let data = store.data().data.lock().unwrap().clone();
    assert!(
        data.contains_key("node:2"),
        "新增节点应补建财务记录：{data:?}"
    );
    assert!(data["node:1"].contains("42"), "已有记录不能被对账覆盖");

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "")).unwrap();
    let rows = form_block(&page)["rows"].as_array().unwrap();
    assert!(
        rows.iter().any(|r| r["id"] == 2),
        "新增节点应出现在编辑表：{rows:?}"
    );
}

/// Covers AE4：到期已过但在线的节点，日期向后滚动、不发事件。
#[test]
fn overdue_online_node_rolls_forward() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((1, "edge-1".into(), true));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let past = (today() - chrono::Duration::days(1)).to_string();
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 10.0, "USD", "monthly", Some(&past)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let emitted = tick(&mut store, &instance);
    assert!(emitted.is_empty(), "滚动的节点不发提醒");
    let rec = store.data().data.lock().unwrap()["node:1"].clone();
    assert!(!rec.contains(&past), "到期日应已向后滚动");
}

/// Covers AE5：刚进阈值窗口的节点 emit plugin_expiry_soon，载荷字段完整。
#[test]
fn threshold_node_emits_event() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let soon = (today() + chrono::Duration::days(7)).to_string();
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 10.0, "USD", "monthly", Some(&soon)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    tick(&mut store, &instance);
    let events = store.data().emitted.lock().unwrap().clone();
    assert_eq!(events.len(), 1, "窗口第一天发一次");
    assert_eq!(events[0].0, "plugin_expiry_soon");
    let payload: serde_json::Value = serde_json::from_str(&events[0].1).unwrap();
    assert_eq!(payload["node_id"], 7);
    assert_eq!(payload["days_left"], 7);
    assert_eq!(payload["threshold_days"], 7);
    assert_eq!(payload["expires_at"], soon);
}

/// 窗口内每天一条：同一天重复一拍不重复发，跨天（days_left 变小）再发一条。
#[test]
fn window_notifies_daily_without_repeating_within_a_day() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let soon = (today() + chrono::Duration::days(3)).to_string();
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 10.0, "USD", "monthly", Some(&soon)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    assert_eq!(
        tick(&mut store, &instance),
        vec!["plugin_expiry_soon"],
        "进窗口先发一条"
    );
    // 同一个小时里再来两拍：days_left 没变，一条都不该多发。
    assert!(
        tick(&mut store, &instance).is_empty(),
        "同一天内不该重复提醒"
    );
    assert!(
        tick(&mut store, &instance).is_empty(),
        "同一天内不该重复提醒"
    );

    // 第二天：桩宿主的时钟固定，用「把到期日提前一天」等价表达时间前进一天
    // （days_left 3 → 2）。记录整条改掉会把被测的 last_notified 一起抹掉，
    // 所以读出来只改到期日再写回。
    let mut rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert!(
        rec.get("last_notified").is_some_and(|v| !v.is_null()),
        "提醒后应记下当天已发：{rec}"
    );
    rec["expires_at"] = serde_json::json!((today() + chrono::Duration::days(2)).to_string());
    seed(&store, "node:7", &rec.to_string());

    assert_eq!(
        tick(&mut store, &instance),
        vec!["plugin_expiry_soon"],
        "跨天应再提醒一条"
    );
}

/// 窗口外不提醒——不会提前几十天就开始打扰。
#[test]
fn outside_window_is_silent() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let later = (today() + chrono::Duration::days(30)).to_string();
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 10.0, "USD", "monthly", Some(&later)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    assert!(
        tick(&mut store, &instance).is_empty(),
        "30 天后到期，7 天窗口外不发"
    );
}

/// 面板 kv 里的 `threshold_days` 覆盖 config 记录里的值：提醒窗口按 kv 走。
#[test]
fn kv_threshold_overrides_config_record() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let soon = (today() + chrono::Duration::days(3)).to_string();
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 10.0, "USD", "monthly", Some(&soon)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed_kv(&store, "threshold_days", "3");

    tick(&mut store, &instance);
    let events = store.data().emitted.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "应落在 kv 的 3 天窗口，而不是 config 的 7 天：{events:?}"
    );
    let payload: serde_json::Value = serde_json::from_str(&events[0].1).unwrap();
    assert_eq!(payload["days_left"], 3);
    assert_eq!(payload["threshold_days"], 3);
    assert_eq!(payload["expires_at"], soon);
}

/// kv 里不是正整数时当没配、回退 config 记录——而不是把阈值咽成 0 后静默不发
/// （`days_left == 0` 永远不成立，通知会一声不响地消失）。
#[test]
fn invalid_kv_threshold_falls_back_to_config_record() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let soon = (today() + chrono::Duration::days(7)).to_string();
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 10.0, "USD", "monthly", Some(&soon)),
    );
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed_kv(&store, "threshold_days", "0");

    tick(&mut store, &instance);
    let events = store.data().emitted.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "0 不是有效阈值，应回退 config 的 7：{events:?}"
    );
    let payload: serde_json::Value = serde_json::from_str(&events[0].1).unwrap();
    assert_eq!(payload["threshold_days"], 7);
}

/// Covers AE3：尚无汇率缓存时页面显示「汇率不可用」。
/// U3 之后 render_page 自己也会试一次（KTD3），失败原因与尝试时间一并上提示条。
#[test]
fn page_warns_when_fx_unavailable() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    // http_body 保持 None：拉取失败。 // 拉取失败
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    call_unit(&mut store, &instance, "on_tick"); // 尝试拉，失败
    let page = call_json(&mut store, &instance, "render_page", "{}");
    assert!(page.contains("汇率不可用"), "页面应提示汇率不可用：{page}");
    assert!(
        page.contains("尚未成功拉取过汇率"),
        "页面应说明从未成功拉取过：{page}"
    );
    // 统计格里的金额印「—」（没有汇率就没有数），但展示币种的下拉照常给——
    // 否则没缓存的部署连币种都换不了。
    let parsed: serde_json::Value = serde_json::from_str(&page).unwrap();
    assert_eq!(stat_value(&parsed, "年化续费总成本"), "—");
    assert_eq!(stat_control(&parsed)["value"], "CNY");
}

/// Covers AE3（R4/KTD3）：无缓存 + 拉取成功——打开页面即触发一次 http_get，
/// 页面立刻有汇率更新时间与统计块，不必等 tick。
#[test]
fn render_page_fetches_fx_when_cache_missing() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "paid")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("paid", 10.0, "USD", "monthly", None),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    assert_eq!(http_calls(&store), 1, "首屏应恰好拉一次汇率");
    let notices = notice_texts(&page);
    assert!(
        notices
            .iter()
            .any(|t| t.contains(&format!("汇率基准 CNY，更新时间 {}", ts(NOW)))),
        "页面应显示刷新后的汇率时间：{notices:?}"
    );
    assert!(
        page["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["type"] == "stat"),
        "拉到汇率后应有统计块：{page}"
    );
    let data = store.data().data.lock().unwrap().clone();
    assert!(data.contains_key("fx"), "首屏拉取的汇率应落缓存");
    assert!(!data.contains_key("fx_status"), "成功的拉取不留失败记录");
}

/// Covers AE4（R5/KTD4）：无缓存 + 拉取失败——warning 条含「尚未成功拉取过汇率」
/// 与具体失败原因（http 负错误码分类）和尝试时间。
#[test]
fn render_page_warns_with_failure_reason_when_fetch_fails() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // http_body 保持 None → 桩宿主返回 -4
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    assert_eq!(http_calls(&store), 1, "首屏应尝试过一次");
    let text = &notice_texts(&page)[0];
    assert!(
        text.contains("尚未成功拉取过汇率"),
        "应区分「从未成功拉取过」：{text}"
    );
    assert!(
        text.contains("网络请求失败或超时"),
        "应带上可读的失败原因：{text}"
    );
    assert!(text.contains(&ts(NOW)), "应带上尝试时间：{text}");
    let data = store.data().data.lock().unwrap().clone();
    assert!(!data.contains_key("fx"), "失败的拉取不写缓存");
    assert!(data.contains_key("fx_status"), "失败原因应落盘：{data:?}");
}

/// KTD3：有缓存（且陈旧）时打开页面不拉——刷新交给每小时 tick。
#[test]
fn render_page_does_not_fetch_when_cache_present() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // 拉的话会失败：计数为 0 才说明根本没试
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(&store, "fx", &fx_record("CNY", NOW - 86_400));

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    assert_eq!(http_calls(&store), 0, "有缓存就不该再拉");
    assert_eq!(
        notice_texts(&page),
        vec![format!("汇率基准 CNY，更新时间 {}", ts(NOW - 86_400))],
        "有缓存且无失败记录时提示条维持现状"
    );
}

/// R5/KTD4：有缓存 + 存在失败记录——保留汇率基准条，并追加一行失败原因。
#[test]
fn cached_page_appends_last_refresh_failure() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(&store, "fx", &fx_record("CNY", NOW - 7_200));
    seed(
        &store,
        "fx_status",
        &fx_status_record("网络请求失败或超时", NOW),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    assert_eq!(http_calls(&store), 0, "有缓存不拉");
    let notices = notice_texts(&page);
    assert!(
        notices
            .iter()
            .any(|t| t.contains(&format!("汇率基准 CNY，更新时间 {}", ts(NOW - 7_200)))),
        "汇率基准条保留：{notices:?}"
    );
    assert!(
        notices.iter().any(|t| t.contains(&format!(
            "最近一次刷新 {} 失败：网络请求失败或超时",
            ts(NOW)
        ))),
        "应追加失败原因与尝试时间：{notices:?}"
    );
}

/// `fx_status` 里存进非 JSON / 形状不对的值时，失败行直接丢掉、页面照常渲染：
/// 半截写入（或将来改了 `FxStatus` 字段）不该让整页打不开。
#[test]
fn junk_fx_status_does_not_break_the_page() {
    let engine = engine();
    let wasm = build_wasm();

    for junk in ["{半截的 JSON", r#"{"reason":123,"attempted_at":"昨天"}"#] {
        let host = Host::default();
        let (mut store, instance) = instantiate(&engine, &wasm, host);
        seed(
            &store,
            "config",
            r#"{"target_currency":"CNY","threshold_days":7}"#,
        );
        seed(&store, "fx", &fx_record("CNY", NOW - 3_600));
        seed(&store, "fx_status", junk);

        let page: serde_json::Value =
            serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

        assert_eq!(http_calls(&store), 0, "有缓存不拉");
        assert_eq!(page["title"], "财务统计", "页面应照常渲染：{page}");
        assert_eq!(
            notice_texts(&page),
            vec![format!("汇率基准 CNY，更新时间 {}", ts(NOW - 3_600))],
            "读不出的失败记录应被丢掉，不留失败提示条（junk={junk}）"
        );
    }
}

/// 协议约定：toast 只挂在 action 响应上——首屏（render_page）不带 toast，
/// 否则每次打开页面都要弹一次没有来由的提示。
#[test]
fn render_page_carries_no_toast() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    assert!(page.get("toast").is_none(), "首屏不该带 toast：{page}");
    assert_eq!(
        page["title"], "财务统计",
        "仍应是一份正常的页面描述：{page}"
    );
}

/// 认不出的动作不报错也不弹提示：当作「没带动作」返回一份普通页面描述，
/// 且不触发任何 http_get（动作路径不隐式拉取）。
#[test]
fn unknown_action_returns_plain_page_without_toast() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // http_body 保持 None：拉了会失败
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"nope"}"#,
    ))
    .unwrap();

    assert_eq!(http_calls(&store), 0, "未注册的动作不该触发 http_get");
    assert!(
        resp.get("toast").is_none(),
        "未注册的动作不该弹提示：{resp}"
    );
    assert_eq!(
        resp["title"], "财务统计",
        "仍应是一份正常的页面描述：{resp}"
    );
    assert_eq!(
        form_block(&resp)["action"],
        "save_node",
        "页面结构完整（form 块仍在）：{resp}"
    );
}

/// KTD3：保存这条路不拉汇率——保存不阻塞在网络往返上（切币种与手动刷新
/// 各自显式拉一次，见 set_currency / refresh_fx_toasts_success_and_failure）。
#[test]
fn save_node_action_does_not_fetch_fx() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // 拉了会失败，正好用计数断言"没拉"
    declare_host_nodes(&host, &[(1, "edge-1")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 10.0, "USD", "monthly", None),
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"save_node","id":1,"name":"edge-renamed","price":10.0,
            "currency":"USD","billing_cycle":"monthly","expires_at":""}"#,
    ))
    .unwrap();

    assert_eq!(http_calls(&store), 0, "保存这条路径不该拉汇率");
    assert_eq!(toast_of(&resp), ("success".into(), "已保存".into()));
    // 没缓存时页面照样给出「尚未成功拉取过」的 warning（现有语义不变）。
    let notices = notice_texts(&resp);
    assert!(
        notices.iter().any(|t| t.contains("尚未成功拉取过汇率")),
        "无缓存时 action 返回的页面仍应 warning：{notices:?}"
    );
}

/// R5/KTD4：拉取成功后失败记录被清除。
#[test]
fn successful_refresh_clears_failure_status() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "fx_status",
        &fx_status_record("网络请求失败或超时", NOW - 3_600),
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"refresh_fx"}"#,
    ))
    .unwrap();

    assert_eq!(toast_of(&resp).0, "success");
    let data = store.data().data.lock().unwrap().clone();
    assert!(data.contains_key("fx"), "成功应写入汇率缓存");
    assert!(
        !data.contains_key("fx_status"),
        "成功应清掉失败记录：{data:?}"
    );
    assert!(
        !notice_texts(&resp).iter().any(|t| t.contains("失败")),
        "清掉失败记录后页面不应再提失败：{:?}",
        notice_texts(&resp)
    );
}

/// R5/KTD4：失败记录写在 refresh_fx 内部，tick 这条路径同样留痕；
/// 原因按错误种类分类（非 JSON 响应、响应缺 rates）。
#[test]
fn failure_reasons_are_classified_and_recorded_everywhere() {
    let engine = engine();
    let wasm = build_wasm();

    // 网络失败（http 负错误码 -4）：tick 也要记。
    let host = Host::default();
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    tick(&mut store, &instance);
    let st: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    assert_eq!(
        st["reason"], "网络请求失败或超时",
        "负错误码应分类成可读文案：{st}"
    );
    assert_eq!(st["attempted_at"], NOW, "应记下尝试时间");

    // 响应不是 JSON。
    let host = Host::default();
    host.http_body
        .lock()
        .unwrap()
        .replace("<html>502</html>".into());
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    tick(&mut store, &instance);
    let st: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    let reason = st["reason"].as_str().unwrap();
    assert!(
        reason.contains("JSON"),
        "解析失败要说明是 JSON 问题：{reason}"
    );

    // 是 JSON 但没有 rates。
    let host = Host::default();
    host.http_body
        .lock()
        .unwrap()
        .replace(r#"{"amount":1.0,"base":"CNY"}"#.into());
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    tick(&mut store, &instance);
    let st: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    assert!(
        st["reason"].as_str().unwrap().contains("rates"),
        "缺 rates 要有自己的文案：{st}"
    );

    // 非 2xx（宿主错误码 -5）：生产里由 host_funcs 的响应状态分支产生，
    // 桩宿主靠 http_error 覆盖出来。
    let host = Host::default();
    *host.http_error.lock().unwrap() = Some(-5);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    tick(&mut store, &instance);
    let st: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    assert!(
        st["reason"].as_str().unwrap().contains("非 2xx"),
        "-5 应描述成非 2xx 响应：{st}"
    );

    // 未登记的错误码（-7 是 emit_event 的，不该出现在 http 分类里）：兜底
    // 文案要原样带上码值，操作员才有线索去查。
    let host = Host::default();
    *host.http_error.lock().unwrap() = Some(-7);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    tick(&mut store, &instance);
    let st: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    assert!(
        st["reason"].as_str().unwrap().contains("宿主返回错误码 -7"),
        "未登记的码要走兜底并带上码值：{st}"
    );
}

/// 页面钩子的开销随机器数线性增长,而宿主给的预算是每次调用固定的(见仓库
/// README「资源限制」的钩子那一档)。按那个预算跑一个真实规模的页面:一百台
/// 机器的财务记录必须渲染得出来——超出预算的那次,生产里就是点页面回 502
/// （实测 100 台约 930 万；页面渲染里的对账要读一次宿主节点表，那是这份开销的
/// 大头，再往上加机器时先看这里）。
#[test]
fn page_renders_within_the_production_fuel_budget() {
    /// 宿主的 `plugin.hook_fuel_limit` 默认值。真源是 monitor 仓
    /// `src/plugin/host.rs` 的 `DEFAULT_HOOK_FUEL_LIMIT`(拆仓时值为 20_000_000）。
    /// 这是跨仓手抄常量:monitor 调低它而这里没跟,本测试会用旧预算假绿,
    /// 而生产页面开始 502。改宿主该常量时同步这里。
    const PROD_HOOK_FUEL: u64 = 20_000_000;
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    for i in 1..=100 {
        host.nodes
            .lock()
            .unwrap()
            .push((i, format!("edge-{i}"), false));
    }
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    store.set_fuel(PROD_HOOK_FUEL).unwrap();

    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    for i in 1..=100 {
        seed(
            &store,
            &format!("node:{i}"),
            &node_record(
                &format!("edge-{i}"),
                10.0,
                "USD",
                "monthly",
                Some("2027-01-20"),
            ),
        );
    }

    // call_json 在 trap 时 panic:渲染不出来就是这条断言先炸。
    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    let rows = page["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "form")
        .unwrap()["rows"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(rows, 100, "页面要列出全部一百台机器");
}

/// Covers AE1 + AE6：多币种年化汇总换算正确；price=0 不计入。
#[test]
fn page_totals_convert_and_skip_free() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    // rates（base=CNY）：USD=0.14 → 1 USD = 1/0.14 CNY。
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "paid"), (2, "free")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("paid", 10.0, "USD", "monthly", None),
    );
    seed(
        &store,
        "node:2",
        &node_record("free", 0.0, "USD", "monthly", None),
    );

    call_unit(&mut store, &instance, "on_tick");
    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    let stats = stat_block(&page);
    let annual = stat_amount(&page, "年化续费总成本");
    // 10 USD * 12 = 120 USD/年 → /0.14 ≈ 857.14 CNY。免费节点不计入。
    assert!(
        (annual - 120.0 / 0.14).abs() < 1.0,
        "年化应约 {:.2}，实际 {annual}",
        120.0 / 0.14
    );
    // 金额带币种符号：目标币种 CNY → ¥（符号由插件拼好，面板不认识币种）。
    assert!(
        stat_value(&page, "年化续费总成本").starts_with('¥'),
        "金额应带币种符号：{stats}"
    );
}

/// Covers AE2：周期内剩余比例折算。
#[test]
fn remaining_value_prorates_within_cycle() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "edge"), (2, "freebie")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    // 月付 10 USD，30 天周期还剩 15 天 → 5 USD → /0.14 CNY。
    let in15 = (today() + chrono::Duration::days(15)).to_string();
    seed(
        &store,
        "node:1",
        &node_record("edge", 10.0, "USD", "monthly", Some(&in15)),
    );
    // 标成免费的机器：留着价格与到期日也不算剩余。它与 once 走的不是同一条路
    // ——一旦落进「按购买日折算」那支，这台会凭空多出一份剩余价值。
    seed(
        &store,
        "node:2",
        &node_record("freebie", 10.0, "USD", "free", Some(&in15)),
    );

    call_unit(&mut store, &instance, "on_tick");
    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    let remaining = stat_amount(&page, "剩余总价值");
    let expect = 5.0 / 0.14;
    assert!(
        (remaining - expect).abs() < 1.0,
        "只有付费那台折算剩余：应约 {expect:.2}，实际 {remaining}"
    );
}

/// 历史数据里拼错的周期会被 `cycle_months` 静默剔出年化成本（返回 None）——
/// 页面上要看得见：一条 warning 列出全部认不出的取值。统计口径与结果不变。
#[test]
fn unrecognised_billing_cycles_are_surfaced() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(
        &host,
        &[
            (1, "typo-a"),
            (2, "typo-b"),
            (3, "ok"),
            (4, "lifetime"),
            (5, "gratis"),
        ],
    );
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("typo-a", 10.0, "USD", "montly", None),
    );
    seed(
        &store,
        "node:2",
        &node_record("typo-b", 10.0, "USD", "yearlyy", None),
    );
    seed(
        &store,
        "node:3",
        &node_record("ok", 10.0, "USD", "monthly", None),
    );
    // once 与 free 都是统计认得的一次性/免费取值，不该被列进「认不出」的名单。
    seed(
        &store,
        "node:4",
        &node_record("lifetime", 10.0, "USD", "once", None),
    );
    seed(
        &store,
        "node:5",
        &node_record("gratis", 10.0, "USD", "free", None),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    let notices = notice_texts(&page);
    let warned: Vec<&String> = notices
        .iter()
        .filter(|t| t.contains("计费周期无法识别"))
        .collect();
    assert_eq!(warned.len(), 1, "只发一条周期提示：{notices:?}");
    let text = warned[0];
    assert!(text.contains("montly"), "应列出认不出的取值：{text}");
    assert!(text.contains("yearlyy"), "应列出全部认不出的取值：{text}");
    assert!(text.contains("未计入年化成本"), "应说明后果：{text}");
    assert!(
        !text.contains("once") && !text.contains("free") && !text.contains("monthly"),
        "认得出的周期不进名单：{text}"
    );

    // 统计口径不变：只有认得出周期的那台进年化（10 USD/月 → 120 USD/年）；
    // 免费的与一次性的都不进。
    let annual = stat_amount(&page, "年化续费总成本");
    assert!(
        (annual - 120.0 / 0.14).abs() < 1.0,
        "只有认得出周期的那台计年化，实际 {annual}"
    );
}

/// set_currency 持久化到 config，并立即按新币种重算；成功返回提示。
#[test]
fn set_currency_persists_and_recomputes() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"set_currency","value":"EUR"}"#,
    ))
    .unwrap();
    let cfg = store.data().data.lock().unwrap()["config"].clone();
    assert!(cfg.contains("EUR"), "config 应持久化新币种：{cfg}");
    assert_eq!(
        toast_of(&resp),
        ("success".into(), "已切换币种".into()),
        "切币种成功应提示"
    );
}

/// 币种符号跟目标币种走：汇总金额、展示币种的下拉与行里的价格前缀一起换。
#[test]
fn currency_symbols_follow_the_target_currency() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "paid-usd"), (2, "paid-cny")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("paid-usd", 10.0, "USD", "monthly", None),
    );
    seed(
        &store,
        "node:2",
        &node_record("paid-cny", 10.0, "CNY", "yearly", None),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    // 汇总按目标币种 CNY 印 ¥。
    assert!(
        stat_value(&page, "年化续费总成本").starts_with('¥'),
        "汇总应带目标币种符号：{page}"
    );
    // 展示币种是 stat 卡片的第一格（与两个金额同一行），取值与选项都带符号。
    let control = stat_control(&page);
    assert_eq!(control["value"], "CNY");
    assert_eq!(control["action"], "set_currency");
    let opts = option_pairs(&control["options"]);
    assert!(
        opts.contains(&("USD", "$ USD")),
        "展示币种的下拉应带符号：{opts:?}"
    );
    // 行里的价格前缀随**同行**的币种，不随目标币种。
    let rows = form_block(&page)["rows"].as_array().unwrap();
    assert_eq!(rows[0]["price_symbol"], "$", "USD 那台的前缀是 $：{rows:?}");
    assert_eq!(rows[1]["price_symbol"], "¥", "CNY 那台的前缀是 ¥：{rows:?}");

    // 切到 EUR：汇总符号与下拉取值一起变，行前缀不动（节点自己的币种没改）。
    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"set_currency","value":"EUR"}"#,
    ))
    .unwrap();
    assert!(
        stat_value(&resp, "年化续费总成本").starts_with('€'),
        "切币种后汇总符号应跟着换：{resp}"
    );
    assert_eq!(stat_control(&resp)["value"], "EUR");
    let rows = form_block(&resp)["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["price_symbol"], "$",
        "换展示币种不该动节点自己的币种：{rows:?}"
    );
}

/// 编辑表加一列「折算价格」：每行按目标币种换算后的金额。免费节点显示「免费」；
/// 汇率缺失（无缓存或源币种不在 Frankfurter 表里）显示「—」。同币种（节点币种 =
/// 目标币种）直接按本币种 `money()` 格式化——与汇总那两格同源、同一份符号表。
#[test]
fn form_table_shows_price_converted_to_target_currency() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "paid-usd"), (2, "paid-cny"), (3, "gratis")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("paid-usd", 10.0, "USD", "monthly", None),
    );
    seed(
        &store,
        "node:2",
        &node_record("paid-cny", 10.0, "CNY", "yearly", None),
    );
    seed(
        &store,
        "node:3",
        &node_record("gratis", 0.0, "USD", "free", None),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();

    // 字段声明要新增一条「折算价格」，放在「价格」**之前**——目标币种下的金额
    // 是页面主视图（汇总那两格都用它），原币种的价格跟在它后面作为源数据。
    let form = form_block(&page);
    let names: Vec<&str> = form["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    let price_idx = names
        .iter()
        .position(|n| *n == "price")
        .expect("应有 price 字段");
    let display_idx = names
        .iter()
        .position(|n| *n == "display_price")
        .unwrap_or_else(|| panic!("字段声明应有 display_price：{names:?}"));
    assert_eq!(
        display_idx,
        price_idx - 1,
        "折算价格列应在价格列之前：{names:?}"
    );
    let field = form["fields"].as_array().unwrap()[display_idx].clone();
    assert_eq!(field["label"], "折算价格", "列名应是「折算价格」：{field}");
    assert_eq!(
        field["type"], "static",
        "折算价格是派生值，声明成 static 让面板只展示、不渲染可改的输入框：{field}"
    );

    // 行值：10 USD → 1/0.14 CNY；10 CNY → 10 CNY；免费 → "免费"。
    let rows = form["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["display_price"], "¥71.43",
        "10 USD ≈ 71.43 CNY：{rows:?}"
    );
    assert_eq!(
        rows[1]["display_price"], "¥10.00",
        "同币种直接按本币种格式化：{rows:?}"
    );
    assert_eq!(
        rows[2]["display_price"], "免费",
        "免费的机器不显示金额：{rows:?}"
    );

    // 切到 EUR：每行折算价格应立刻跟新目标币种重算，不依赖节点自己的币种。
    // mock body 一直不变（rates[USD]=0.14, rates[CNY]=1.0），target=EUR 后只是
    // base 改写、符号换成 €，数值与 base=CNY 那次同根：10/0.14≈71.43，10/1.0=10。
    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"set_currency","value":"EUR"}"#,
    ))
    .unwrap();
    let rows = form_block(&resp)["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["display_price"], "€71.43",
        "切到 EUR 后 10 USD 折成 10/0.14 EUR：{rows:?}"
    );
    assert_eq!(
        rows[1]["display_price"], "€10.00",
        "10 CNY 在 rates[CNY]=1.0 下折成 10 EUR：{rows:?}"
    );
    assert_eq!(
        rows[2]["display_price"], "免费",
        "免费机器与目标币种无关：{rows:?}"
    );
}

/// 汇率不可用时折算价格列显示「—」——与汇总那两格同一处理。
#[test]
fn display_price_is_dash_when_fx_unavailable() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    // http_body 留空：render_page 里允许的初次拉取会拿 -4 失败，没缓存。
    declare_host_nodes(&host, &[(1, "paid")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("paid", 10.0, "USD", "monthly", None),
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    let rows = form_block(&page)["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["display_price"], "—",
        "汇率缺失时折算价格印「—」：{rows:?}"
    );
}

/// 页面行序必须与 hub 的节点列表一致。hub 列表来自 `SELECT * FROM node ORDER BY
/// sort, id`（用户拖拽排序优先，数字 id 兜底），而 `nodes_query` 回给插件的**正
/// 是这一个顺序**——插件必须原样沿用，不能按记录键重排。
///
/// 宿主这里声明成 12→1 的倒序，与记录键的字符串序（`node:1`、`node:10`、
/// `node:11`、`node:12`、`node:2`……）和数字 id 序（1…12）都不相同，三种候选
/// 排序的结果互不混淆。同时它也是「行序确定」的回归：不能是 `HashMap` 的迭代
/// 序——后者每个实例都不一样，同一份数据两次渲染就可能给出不同的行序。
#[test]
fn form_rows_follow_the_host_node_order() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let names: Vec<(i64, String)> = (1..=12).rev().map(|i| (i, format!("edge-{i}"))).collect();
    declare_host_nodes(
        &host,
        &names
            .iter()
            .map(|(id, n)| (*id, n.as_str()))
            .collect::<Vec<_>>(),
    );
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    for i in 1..=12 {
        // node:3 故意不预置：它会在这次渲染里被对账建出来，行序仍须落在宿主的
        // 位置上，不能先挂在末尾、下一次渲染再跳回中间。
        if i != 3 {
            seed(
                &store,
                &format!("node:{i}"),
                &node_record(&format!("edge-{i}"), 1.0, "USD", "monthly", None),
            );
        }
    }

    let row_ids = |store: &mut Store<Host>| -> Vec<i64> {
        let page: serde_json::Value =
            serde_json::from_str(&call_json(store, &instance, "render_page", "{}")).unwrap();
        form_block(&page)["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect()
    };
    let first = row_ids(&mut store);
    assert_eq!(
        first,
        vec![12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1],
        "行序应与 hub 节点列表同序（宿主序），不是记录键序、也不是数字 id 序"
    );
    assert_eq!(
        row_ids(&mut store),
        first,
        "同一份数据两次渲染的行序必须一致"
    );
}

/// 对账：宿主已不存在的节点，其记录随之删除；宿主仍有的不动。
#[test]
fn reconcile_prunes_records_of_deleted_nodes() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((1, "kept".into(), true)); // 只保留 1
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "node:1",
        &node_record("kept", 1.0, "USD", "monthly", None),
    );
    seed(
        &store,
        "node:99",
        &node_record("gone", 1.0, "USD", "monthly", None),
    );

    tick(&mut store, &instance);
    let data = store.data().data.lock().unwrap().clone();
    assert!(data.contains_key("node:1"), "宿主还在的节点不动");
    assert!(!data.contains_key("node:99"), "宿主已删除的节点记录被清");
}

/// 查不到宿主节点集合时一条都不能动：把它当成空集合会把所有记录删光。
#[test]
fn reconcile_keeps_everything_when_nodes_query_fails() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((1, "kept".into(), true));
    host.nodes_error.lock().unwrap().replace(-8);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    // 一台正落在提醒窗口里的机器：宿主读失败**只**该跳过滚动，提醒照发——它读的
    // 全是插件自己的数据（expires_at + 阈值 + 去重状态），不依赖宿主那份快照。
    let soon = (today() + chrono::Duration::days(7)).to_string();
    seed(
        &store,
        "node:1",
        &node_record("kept", 5.0, "USD", "monthly", Some(&soon)),
    );
    seed(
        &store,
        "node:99",
        &node_record("gone", 5.0, "USD", "monthly", None),
    );

    let emitted = tick(&mut store, &instance);
    let data = store.data().data.lock().unwrap().clone();
    assert!(
        data.contains_key("node:1") && data.contains_key("node:99"),
        "查询失败时一条都不删"
    );
    assert_eq!(
        emitted,
        vec!["plugin_expiry_soon"],
        "宿主查询失败不该吞掉到期提醒"
    );

    // 页面渲染同样以对账兜底，失败路径也不能删。
    let _ = call_json(&mut store, &instance, "render_page", "");
    let data = store.data().data.lock().unwrap().clone();
    assert!(
        data.contains_key("node:99"),
        "渲染页面时的对账失败同样不删记录"
    );
}

/// 插件自己的记录读不出来（超配额 / 数据库错）时**一条都不许改写**：把读失败当成
/// 空集合会让对账把每一台机器都改写成空白记录，操作员填的价格全丢且无从恢复。
#[test]
fn an_unreadable_record_set_never_rewrites_records() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((1, "kept".into(), true));
    host.data_error.lock().unwrap().replace(-6);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("kept", 42.0, "USD", "monthly", None),
    );

    tick(&mut store, &instance);
    let rec = store.data().data.lock().unwrap()["node:1"].clone();
    assert!(rec.contains("42"), "读不到记录时不能改写它：{rec}");

    // 页面也不能装作「一台机器都没有」：空表 + 一条说明。
    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    assert!(
        form_block(&page)["rows"].as_array().unwrap().is_empty(),
        "读不到就如实留空"
    );
    assert!(
        notice_texts(&page)
            .iter()
            .any(|t| t.contains("读不到插件存的节点记录")),
        "要说明为什么是空的：{:?}",
        notice_texts(&page)
    );
    let rec = store.data().data.lock().unwrap()["node:1"].clone();
    assert!(rec.contains("42"), "渲染路径同样不能改写记录：{rec}");
}

/// 事件派发用的是 `plugin.fuel_limit` 那一档（默认 1e6），比页面/tick 的钩子预算
/// 小一个量级：`on_event` 超了这一档在生产里只会表现为一条 fuel_exhausted 记录，
/// 所以这条按生产预算跑一遍。
#[test]
fn on_event_fits_the_production_event_fuel_budget() {
    /// 宿主的 `plugin.fuel_limit` 默认值，真源见 monitor 仓 `src/plugin/host.rs`。
    const PROD_EVENT_FUEL: u64 = 1_000_000;
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());
    store.set_fuel(PROD_EVENT_FUEL).unwrap();

    dispatch_event(
        &mut store,
        &instance,
        &node_added_event(7, "edge-7", 1_700_000_007),
    );
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(rec["name"], "edge-7", "生产事件预算下也要跑完：{rec}");
}

/// 宿主新增节点的事件：实时建出空白记录，不必等下一轮 tick。
#[test]
fn node_added_event_creates_a_blank_record() {
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());

    dispatch_event(
        &mut store,
        &instance,
        &node_added_event(7, "edge-7", 1_700_000_007),
    );
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(rec["name"], "edge-7");
    assert_eq!(rec["price"], 0.0, "新建的是空白记录：{rec}");
    assert_eq!(rec["billing_cycle"], "yearly");
    assert_eq!(
        rec["host_created_at"], 1_700_000_007,
        "记录带上宿主身份：{rec}"
    );
}

/// 同一台机器的事件迟到或重投时不能抹掉操作员已填的数据；身份不同（id 被复用）
/// 才重置。
#[test]
fn a_late_duplicate_node_added_keeps_the_edited_record() {
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());
    seed(
        &store,
        "node:7",
        &node_record_owned("edge-7", 42.0, "USD", "yearly", None, 1_700_000_007),
    );

    dispatch_event(
        &mut store,
        &instance,
        &node_added_event(7, "edge-7", 1_700_000_007),
    );
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(rec["price"], 42.0, "同一台机器的重投不改写记录：{rec}");

    // id 被复用：身份变了，记录必须重置成新机器的空白记录。
    dispatch_event(
        &mut store,
        &instance,
        &node_added_event(7, "edge-7-new", 1_700_000_999),
    );
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(rec["host_created_at"], 1_700_000_999);
    assert_eq!(rec["name"], "edge-7-new");
    assert_eq!(rec["price"], 0.0, "换了机器就不能继承旧价格：{rec}");
}

/// 宿主删除节点的事件：身份相符才删。
#[test]
fn node_deleted_event_removes_a_matching_record() {
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());
    seed(
        &store,
        "node:7",
        &node_record_owned("edge-7", 10.0, "USD", "monthly", None, 1_700_000_007),
    );

    dispatch_event(&mut store, &instance, &node_deleted_event(7, 1_700_000_007));
    assert!(
        !store.data().data.lock().unwrap().contains_key("node:7"),
        "身份相符即删"
    );
}

/// 事件异步派发会乱序：id 已被复用给新机器时，迟到的旧删除事件不能删掉新记录。
#[test]
fn node_deleted_event_ignores_a_reused_id() {
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());
    // 新机器（新身份）已经占了 id 7，记录是新节点的。
    seed(
        &store,
        "node:7",
        &node_record_owned("edge-7-new", 42.0, "USD", "monthly", None, 1_700_000_999),
    );

    dispatch_event(&mut store, &instance, &node_deleted_event(7, 1_700_000_007)); // 旧机器的删除
    let data = store.data().data.lock().unwrap().clone();
    assert!(data.contains_key("node:7"), "身份不符不能删：{data:?}");
    assert!(data["node:7"].contains("42"), "新节点的记录原样保留");
}

/// id 被复用（宿主同一个 id 换了机器）：对账把记录重置成空白，不继承旧机器的价格。
#[test]
fn reconcile_resets_a_record_whose_host_identity_changed() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes
        .lock()
        .unwrap()
        .push((7, "edge-7-new".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    set_created_at(&store, 7, 1_700_000_999); // 宿主那边这个 id 现在属于新机器
    seed(
        &store,
        "node:7",
        &node_record_owned("edge-7-old", 42.0, "USD", "yearly", None, 1_700_000_007),
    );

    tick(&mut store, &instance);
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(
        rec["host_created_at"], 1_700_000_999,
        "身份换成新机器的：{rec}"
    );
    assert_eq!(rec["name"], "edge-7-new");
    assert_eq!(rec["price"], 0.0, "旧机器的价格不能继承：{rec}");
}

/// 升级前留下的记录没有身份字段：对账只采纳宿主的身份，绝不动操作员填的价格。
#[test]
fn reconcile_adopts_host_identity_for_legacy_records() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    host.nodes.lock().unwrap().push((7, "edge-7".into(), false));
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "node:7",
        &node_record("edge-7", 42.0, "USD", "yearly", None),
    );

    tick(&mut store, &instance);
    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:7"]).unwrap();
    assert_eq!(rec["price"], 42.0, "采纳身份不能碰价格：{rec}");
    assert_eq!(
        rec["host_created_at"],
        DEFAULT_CREATED_AT + 7,
        "身份采纳为宿主当前值：{rec}"
    );
}

/// Covers AE1（R1/R2）：form 字段是新式对象声明，列头为中文，币种与周期是
/// 带选项的下拉；选项集合与插件的 `CURRENCIES` / `cycle_months` 覆盖集一致。
#[test]
fn form_fields_declare_labels_and_select_options() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let page: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_page", "{}")).unwrap();
    let form = form_block(&page);

    // 字段顺序即列顺序；每个字段都是对象形态（KTD1 的新式声明）。
    let names: Vec<&str> = form["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "name",
            "display_price",
            "price",
            "currency",
            "billing_cycle",
            "expires_at"
        ],
        "字段集合与顺序不变：{form}"
    );

    // 中文列头（R1）。
    for (name, label) in [
        ("name", "节点名"),
        ("display_price", "折算价格"),
        ("price", "价格"),
        ("currency", "币种"),
        ("billing_cycle", "计费周期"),
        ("expires_at", "到期日"),
    ] {
        assert_eq!(
            field_of(form, name)["label"],
            label,
            "{name} 应有中文标签：{form}"
        );
    }

    // 控件类型（R2）。价格是 `money`（右对齐、两位小数），前缀取自同行
    // `price_symbol` 那一列——面板据此把币种符号摆在价格前。折算价格是
    // `static`：金额已由插件按目标币种拼好（钱符 + 两位小数都在字符串里），
    // 面板只当纯文本展示、不渲染输入控件，也不把它放进提交载荷——它是派生值，
    // 操作员改不动也好。
    assert_eq!(field_of(form, "price")["type"], "money");
    assert_eq!(field_of(form, "price")["prefix_key"], "price_symbol");
    assert_eq!(field_of(form, "display_price")["type"], "static");
    assert_eq!(field_of(form, "expires_at")["type"], "date");
    assert_eq!(field_of(form, "name")["type"], "text");
    assert_eq!(field_of(form, "currency")["type"], "select");
    assert_eq!(field_of(form, "billing_cycle")["type"], "select");

    // 币种下拉选项 = CURRENCIES：展示「¥ CNY」、提交 `CNY`。
    let currencies = option_pairs(&field_of(form, "currency")["options"]);
    assert_eq!(
        currencies,
        [
            ("CNY", "¥ CNY"),
            ("USD", "$ USD"),
            ("EUR", "€ EUR"),
            ("GBP", "£ GBP"),
            ("JPY", "JP¥ JPY"),
            ("CAD", "C$ CAD"),
            ("HKD", "HK$ HKD"),
            ("AUD", "A$ AUD"),
            ("CHF", "CHF CHF"),
            ("SGD", "S$ SGD"),
            ("KRW", "₩ KRW"),
            ("INR", "₹ INR"),
        ],
        "币种选项应是「符号 + 代码」，且与 CURRENCIES 一致"
    );

    // 周期下拉：`{value,label}` 对象形态——面板展示 label、提交 value；
    // value 仍是统计口径认得的字面量，label 是中文。
    let cycles = option_pairs(&field_of(form, "billing_cycle")["options"]);
    assert_eq!(
        cycles,
        [
            ("monthly", "月付"),
            ("quarterly", "季付"),
            ("semiannual", "半年付"),
            ("yearly", "年付"),
            ("biennial", "两年付"),
            ("triennial", "三年付"),
            ("once", "一次性"),
            ("free", "免费"),
        ],
        "周期选项的 value/label 与顺序应与 CYCLE_MONTHS 的配对表一致"
    );
    // 覆盖保证：cycle_months 认得的每个周期都在选项里，外加 once 与 free。
    let values: Vec<&str> = cycles.iter().map(|(v, _)| *v).collect();
    for c in [
        "monthly",
        "quarterly",
        "semiannual",
        "yearly",
        "biennial",
        "triennial",
    ] {
        assert!(
            values.contains(&c),
            "周期选项应覆盖 cycle_months 的 {c}：{values:?}"
        );
    }
    assert!(values.contains(&"once"), "周期选项应含 once：{values:?}");
    assert!(values.contains(&"free"), "周期选项应含 free：{values:?}");
}

/// Covers AE2（R3）：save_node 成功返回「已保存」提示，节点记录落盘，统计重算。
#[test]
fn save_node_toasts_and_persists() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    // rates（base=CNY）：EUR=0.13 → 1 EUR = 1/0.13 CNY。
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    declare_host_nodes(&host, &[(1, "edge-1")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 10.0, "USD", "monthly", None),
    );
    call_unit(&mut store, &instance, "on_tick"); // 先把汇率缓存灌进去，页面才有统计块

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"save_node","id":1,"name":"edge-renamed","price":42.5,
            "currency":"EUR","billing_cycle":"yearly","expires_at":"2027-06-01"}"#,
    ))
    .unwrap();

    assert_eq!(
        toast_of(&resp),
        ("success".into(), "已保存".into()),
        "保存成功应提示"
    );

    let rec: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["node:1"]).unwrap();
    assert_eq!(rec["name"], "edge-renamed");
    assert_eq!(rec["price"], 42.5);
    assert_eq!(rec["currency"], "EUR");
    assert_eq!(rec["billing_cycle"], "yearly");
    assert_eq!(rec["expires_at"], "2027-06-01");

    // 响应里的新页面描述已按新数据重算：42.5 EUR/年 → /0.13 CNY。
    let annual = stat_amount(&resp, "年化续费总成本");
    assert!(
        (annual - 42.5 / 0.13).abs() < 1.0,
        "年化应随保存重算，实际 {annual}"
    );
    // 这台改成 EUR 后，编辑表里它的价格前缀应跟着换成 €。
    let rows = form_block(&resp)["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["price_symbol"], "€",
        "价格前缀应随同行币种：{rows:?}"
    );
}

/// save_node 失败路径：目标记录不存在时不谎报成功，也不凭空建记录。
#[test]
fn save_node_without_record_toasts_error() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"save_node","id":404,"price":9.0}"#,
    ))
    .unwrap();
    let (kind, text) = toast_of(&resp);
    assert_eq!(kind, "error", "保存失败应给 error 提示");
    assert!(text.contains("不存在"), "文案应说明未保存：{text}");
    assert!(
        !store.data().data.lock().unwrap().contains_key("node:404"),
        "失败的保存不应建出记录"
    );
}

/// save_node 失败路径：请求里没有 id —— 连读盘都不该发生，直接回 error，不建记录。
#[test]
fn save_node_without_id_toasts_error() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // 拉了会失败：计数为 0 才说明没拉
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"save_node","price":9.0}"#,
    ))
    .unwrap();

    let (kind, text) = toast_of(&resp);
    assert_eq!(kind, "error", "缺 id 应给 error 提示");
    assert!(
        text.contains("未指定要保存的节点"),
        "文案应说明缺 id：{text}"
    );
    assert_eq!(http_calls(&store), 0, "这条路径不该拉汇率");
    let data = store.data().data.lock().unwrap().clone();
    assert!(
        !data.keys().any(|k| k.starts_with("node:")),
        "缺 id 的保存不该建出任何节点记录：{data:?}"
    );
}

/// refresh_fx 的两个分支各有对应文案：拉到汇率提示成功，拉不到提示失败。
#[test]
fn refresh_fx_toasts_success_and_failure() {
    let engine = engine();
    let wasm = build_wasm();

    // 成功：http 有应答，缓存写入。
    let host = Host::default();
    host.http_body.lock().unwrap().replace(fx_json("CNY"));
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    let ok: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"refresh_fx"}"#,
    ))
    .unwrap();
    assert_eq!(toast_of(&ok).0, "success", "刷新成功应给 success 提示");
    assert!(
        store.data().data.lock().unwrap().contains_key("fx"),
        "成功应写入汇率缓存"
    );

    // 失败：http 返回错误码（桩宿主 -4），缓存不写、提示为失败。
    let host = Host::default(); // http_body 保持 None
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    let bad: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"refresh_fx"}"#,
    ))
    .unwrap();
    let (kind, text) = toast_of(&bad);
    assert_eq!(kind, "error", "刷新失败应给 error 提示");
    assert!(text.contains("汇率刷新失败"), "文案应说明失败：{text}");
    // 没缓存：文案要与页面的「尚未成功拉取过汇率，统计暂缺」一致，不能说沿用缓存。
    assert!(
        text.contains("尚未成功拉取过汇率"),
        "无缓存时文案应说明统计暂缺：{text}"
    );
    assert!(!text.contains("沿用"), "无缓存时不该谎称沿用旧缓存：{text}");
    // 失败原因取自插件刚落盘的记录——不硬编码原因文本，但仍能挡住「把原因丢掉」。
    let persisted: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    let reason = persisted["reason"].as_str().unwrap();
    assert!(
        text.contains(reason),
        "文案应带上落盘的失败原因 {reason:?}：{text}"
    );
    assert!(
        !store.data().data.lock().unwrap().contains_key("fx"),
        "失败的刷新不应写入汇率缓存"
    );
}

/// R5/KTD4：refresh_fx 失败但**有**旧缓存时，toast 说明统计沿用缓存并给出
/// 原因，而不是像无缓存那样说统计暂缺。
#[test]
fn refresh_fx_failure_toast_mentions_cache_and_reason() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default(); // http_body 保持 None → 拉取失败
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "config",
        r#"{"target_currency":"CNY","threshold_days":7}"#,
    );
    seed(&store, "fx", &fx_record("CNY", NOW - 86_400));

    let resp: serde_json::Value = serde_json::from_str(&call_json(
        &mut store,
        &instance,
        "on_action",
        r#"{"action":"refresh_fx"}"#,
    ))
    .unwrap();

    let (kind, text) = toast_of(&resp);
    assert_eq!(kind, "error", "刷新失败应给 error 提示");
    assert!(
        text.contains("沿用最近一次缓存"),
        "有缓存时文案应说明沿用缓存：{text}"
    );
    assert!(!text.contains("统计暂缺"), "有缓存时不该说统计暂缺：{text}");
    let persisted: serde_json::Value =
        serde_json::from_str(&store.data().data.lock().unwrap()["fx_status"]).unwrap();
    let reason = persisted["reason"].as_str().unwrap();
    assert!(
        text.contains(reason),
        "文案应带上落盘的失败原因 {reason:?}：{text}"
    );
    // 旧缓存仍在，统计照旧有依据。
    assert_eq!(
        store.data().data.lock().unwrap()["fx"],
        fx_record("CNY", NOW - 86_400)
    );
}

/// 面板的「测试」会合成 `node_id: 0` 的事件（真实节点 id 为正）：这类事件必须被
/// 忽略。合成事件走的正是真实的数据写分支，不挡住的话一次自检就在财务页留下一行
/// 名为 test 的假节点——一个测试按钮顺手改了数据，是最难解释的那类副作用。
#[test]
fn synthetic_test_events_are_ignored() {
    let engine = engine();
    let wasm = build_wasm();
    let (mut store, instance) = instantiate(&engine, &wasm, Host::default());

    dispatch_event(&mut store, &instance, &node_added_event(0, "test", NOW));
    assert!(
        !store.data().data.lock().unwrap().contains_key("node:0"),
        "合成事件不该建出记录：{:?}",
        store.data().data.lock().unwrap()
    );
    dispatch_event(&mut store, &instance, &node_deleted_event(0, NOW));
    assert!(
        store.data().data.lock().unwrap().is_empty(),
        "合成事件也不该删掉任何东西"
    );

    // 回归：真实 id 照旧（这一对先建后删，净效果为零，正是宿主测试派发的那一组）。
    dispatch_event(
        &mut store,
        &instance,
        &node_added_event(7, "edge-7", 1_700_000_007),
    );
    assert!(
        store.data().data.lock().unwrap().contains_key("node:7"),
        "真实 id 照旧建记录"
    );
    dispatch_event(&mut store, &instance, &node_deleted_event(7, 1_700_000_007));
    assert!(
        !store.data().data.lock().unwrap().contains_key("node:7"),
        "真实 id 照旧按身份删"
    );
}

/// 主题挂载点：插件给详情页事实块与卡片角标。主题不认识本插件，所以片段里
/// 只有通用形态（facts / badge），续费文案由插件自己拼。
#[test]
fn theme_slot_renders_facts_and_badges_from_plugin_records() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    declare_host_nodes(
        &host,
        &[(1, "paid"), (2, "free"), (3, "plain"), (4, "unrecorded")],
    );
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    let in10 = (today() + chrono::Duration::days(10)).to_string();
    let past = (today() - chrono::Duration::days(2)).to_string();
    seed(
        &store,
        "node:1",
        &node_record("paid", 12.5, "USD", "monthly", Some(&in10)),
    );
    seed(
        &store,
        "node:2",
        &node_record("free", 0.0, "USD", "free", None),
    );
    seed(
        &store,
        "node:3",
        &node_record("plain", 30.0, "CNY", "yearly", Some(&past)),
    );

    let ctx = serde_json::json!({
        "slot": "node.detail",
        "nodes": [
            {"id": 1, "name": "paid", "country": "US", "public": true},
            {"id": 2, "name": "free", "country": "DE", "public": true},
            {"id": 3, "name": "plain", "country": "GB", "public": true},
            {"id": 4, "name": "unrecorded", "country": "JP", "public": true},
        ],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();

    let blocks = out["nodes"]["1"].as_array().expect("付费机器应有片段");
    let facts = blocks[0]["items"].as_array().unwrap();
    let renewal = facts
        .iter()
        .find(|f| f["label"] == "续费")
        .expect("应有续费事实");
    assert_eq!(renewal["value"], "$12.50 / 月付", "续费文案由插件拼好");
    let expiry = facts
        .iter()
        .find(|f| f["label"] == "到期")
        .expect("应有到期事实");
    assert_eq!(expiry["value"], in10);

    // 免费机器：价格列写多少都不作数，文案是「免费」。
    let free = out["nodes"]["2"].as_array().unwrap();
    let renewal = free[0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["label"] == "续费")
        .unwrap();
    assert_eq!(renewal["value"], "免费");

    // 没有记录的节点（host 里有、插件记录里没有）不产生片段。
    assert!(
        out["nodes"].get("4").is_none(),
        "没有财务记录的机器不应有片段"
    );

    // 卡片挂载点：角标带语气。10 天后到期不算临近（warn 的门槛是 7 天），过期算 danger。
    let ctx = serde_json::json!({
        "slot": "node.card",
        "nodes": [{"id": 1, "name": "paid", "country": "US", "public": true}],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    let badge = &out["nodes"]["1"][0];
    assert_eq!(badge["type"], "badge");
    assert_eq!(badge["text"], "10 天后到期");
    assert_eq!(badge["tone"], "neutral");

    let ctx = serde_json::json!({
        "slot": "node.card",
        "nodes": [{"id": 3, "name": "plain", "country": "GB", "public": true}],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    let badge = &out["nodes"]["3"][0];
    assert_eq!(badge["text"], "已过期 2 天");
    assert_eq!(badge["tone"], "danger");

    // 未知挂载点：不给任何片段，而不是给一份胡编的内容。
    let ctx = serde_json::json!({
        "slot": "node.unknown",
        "nodes": [{"id": 1, "name": "paid", "country": "US", "public": true}],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    assert!(
        out["nodes"].as_object().unwrap().is_empty(),
        "未知挂载点没有片段"
    );
}

/// 挂载点不拉汇率：它是公开页的常驻读路径，一次网络往返会让访客等。
#[test]
fn theme_slot_does_not_fetch_fx() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    declare_host_nodes(&host, &[(1, "paid")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed(
        &store,
        "node:1",
        &node_record("paid", 12.5, "USD", "monthly", None),
    );

    let ctx = serde_json::json!({
        "slot": "node.detail",
        "nodes": [{"id": 1, "name": "paid", "country": "US", "public": true}],
    })
    .to_string();
    let _ = call_json(&mut store, &instance, "render_theme_slot", &ctx);
    assert_eq!(http_calls(&store), 0, "挂载点不该发起 http 请求");
}

/// 主题挂载点的口径边界：插件在面板上不肯说的话，公开页也不替它说。
#[test]
fn theme_slot_keeps_its_business_rules_honest() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    declare_host_nodes(&host, &[(1, "typo"), (2, "bad-date"), (3, "reused")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);

    // 周期拼错（面板会提醒「无法识别」）：不回落成「一次性」——那是一句它自己都
    // 不肯说的话，会把按月付费的机器说成一次性付费。
    seed(
        &store,
        "node:1",
        &node_record("typo", 10.0, "USD", "montly", None),
    );
    // 到期日存坏：既不写成「永不到期」，也不给角标。
    seed(
        &store,
        "node:2",
        &node_record("bad-date", 20.0, "USD", "yearly", Some("2027-02-30")),
    );
    // 记录属于一台已被删掉的机器（宿主把 id 复用给了新机器）：一条都不给。
    seed(
        &store,
        "node:3",
        &node_record_owned("reused", 30.0, "USD", "monthly", None, 111),
    );

    let ctx = serde_json::json!({
        "slot": "node.detail",
        "nodes": [
            {"id": 1, "name": "typo", "country": "US", "public": true},
            {"id": 2, "name": "bad-date", "country": "US", "public": true},
            {"id": 3, "name": "reused", "country": "US", "public": true, "created_at": 222},
        ],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();

    let facts = out["nodes"]["1"][0]["items"].as_array().unwrap();
    assert_eq!(
        facts.iter().find(|f| f["label"] == "续费").unwrap()["value"],
        "$10.00",
        "认不出的周期只给金额，不给周期标签"
    );

    let facts = out["nodes"]["2"][0]["items"].as_array().unwrap();
    assert_eq!(
        facts.iter().find(|f| f["label"] == "续费").unwrap()["value"],
        "$20.00 / 年付"
    );
    assert!(
        facts.iter().all(|f| f["label"] != "到期"),
        "到期日存坏时不写到期事实：写成「永不到期」是谎报"
    );

    assert!(
        out["nodes"].get("3").is_none(),
        "记录身份与当前机器对不上时，不能把上一台机器的价格挂过来"
    );

    // 卡片槽位：存坏的到期日不给角标；身份不符的节点也不给。
    let ctx = serde_json::json!({
        "slot": "node.card",
        "nodes": [
            {"id": 2, "name": "bad-date", "country": "US", "public": true},
            {"id": 3, "name": "reused", "country": "US", "public": true, "created_at": 222},
        ],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    assert!(
        out["nodes"].as_object().unwrap().is_empty(),
        "存坏的到期日与身份不符的记录都不产生角标: {out}"
    );
}

/// 角标的语气档位与面板的提醒窗口同源：把阈值配成 14 天，第 10 天就该是 warn。
#[test]
fn theme_slot_badge_follows_the_configured_reminder_window() {
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    declare_host_nodes(&host, &[(1, "edge-1")]);
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    seed_kv(&store, "threshold_days", "14");
    let in10 = (today() + chrono::Duration::days(10)).to_string();
    seed(
        &store,
        "node:1",
        &node_record("edge-1", 10.0, "USD", "monthly", Some(&in10)),
    );

    let ctx = serde_json::json!({
        "slot": "node.card",
        "nodes": [{"id": 1, "name": "edge-1", "country": "US", "public": true}],
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    assert_eq!(out["nodes"]["1"][0]["text"], "10 天后到期");
    assert_eq!(
        out["nodes"]["1"][0]["tone"], "warn",
        "阈值改成 14 天后，10 天已是窗口内"
    );
}

/// 卡片槽位一次把全部可见节点塞进上下文：每节点单独分配一块读缓冲会在节点多时
/// 撞穿钩子预算，宿主把整个插件响应丢掉，所有机器一起失去角标。这条按生产预算
/// 跑五百台机器，钉住那条悬崖。
#[test]
fn card_slot_fits_the_production_fuel_budget_at_fleet_scale() {
    /// 见 `page_renders_within_the_production_fuel_budget`：宿主
    /// `plugin.hook_fuel_limit` 的默认值，跨仓手抄常量。
    const PROD_HOOK_FUEL: u64 = 20_000_000;
    let engine = engine();
    let wasm = build_wasm();
    let host = Host::default();
    let nodes_spec: Vec<(i64, String)> = (1..=500).map(|i| (i, format!("edge-{i}"))).collect();
    for (id, name) in &nodes_spec {
        host.nodes.lock().unwrap().push((*id, name.clone(), false));
    }
    let (mut store, instance) = instantiate(&engine, &wasm, host);
    store.set_fuel(PROD_HOOK_FUEL).unwrap();
    let in10 = (today() + chrono::Duration::days(10)).to_string();
    for (id, name) in &nodes_spec {
        seed(
            &store,
            &format!("node:{id}"),
            &node_record(name, 10.0, "USD", "monthly", Some(&in10)),
        );
    }

    let ctx = serde_json::json!({
        "slot": "node.card",
        "nodes": nodes_spec
            .iter()
            .map(|(id, name)| serde_json::json!({"id": id, "name": name, "country": "US", "public": true}))
            .collect::<Vec<_>>(),
    })
    .to_string();
    // 撞穿预算就是 trap：call_json 会 panic，这条断言先炸。
    let out: serde_json::Value =
        serde_json::from_str(&call_json(&mut store, &instance, "render_theme_slot", &ctx)).unwrap();
    assert_eq!(
        out["nodes"].as_object().unwrap().len(),
        500,
        "五百台机器全部要有角标"
    );
}
