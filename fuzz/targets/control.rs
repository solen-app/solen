//! 控制协议的请求：信封、`auth` 与各方法（含 0.7.0 新增批次、浏览器、插件账号与诊断包导出）参数怎么写都不 panic。

#![no_main]

const METHODS: [&str; 22] = [
    "auth",
    "tasks.paste",
    "tasks.choose",
    "tasks.setHeaders",
    "tasks.setSpeedLimit",
    "settings.set",
    "plugins.addRepo",
    "plugins.inspect",
    "plugins.install",
    "plugins.setSetting",
    "plugins.setSite",
    "plugins.setDefaultAccount",
    "plugins.logout",
    "browser.register",
    "batches.paste",
    "batches.importPaths",
    "batches.rename",
    "batches.setPreferences",
    "batches.setChecked",
    "batches.setItemOverride",
    "batches.act",
    "diagnostics.export",
];

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    solen_control::parses(text);

    // 将原始输入直接作为某方法的 params 包装进合法 JSON-RPC 2.0 信封，提高各 0.7.0 方法参数反序列化的穿透率
    if let Some((&first, rest)) = data.split_first()
        && let Ok(params) = std::str::from_utf8(rest)
    {
        let method = METHODS[usize::from(first) % METHODS.len()];
        let wrapped =
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#);
        solen_control::parses(&wrapped);
    }
});
