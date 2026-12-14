//! cURL 命令解析（bash 与 Windows cmd 双语法、选项与请求头校验、同源核对）：怎么写都不 panic。

#![no_main]

use hs_m3u8_core::Url;

libfuzzer_sys::fuzz_target!(|text: &str| {
    let target = Url::parse("https://example.com/file.mp4").expect("常量地址");
    let candidates = [
        text.to_owned(),
        format!("curl {text}"),
        format!("curl.exe {text}"),
        format!("curl.exe ^\"{text}^\" ^\n  -H ^\"Referer: https://example.com/^\" ^"),
    ];
    for candidate in &candidates {
        if let Ok(req) = solen_app::curl::parse(candidate) {
            let _same = req.check_target(&target);
        }
    }
});
