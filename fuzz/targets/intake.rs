//! 粘贴、剪贴板与批量文本输入：多行拆解、批量命名模板、配置解析与敏感文本脱敏怎么写都不 panic。

#![no_main]

use std::path::Path;

libfuzzer_sys::fuzz_target!(|text: &str| {
    let _split = solen_app::intake::split(text, Path::new("/downloads"));
    let _renamed = solen_app::apply_naming_template(text, 1, 10, "demo-title", "mp4");
    let _exts = solen_app::parse_browser_extensions(text);
    let _dht = solen_app::parse_dht_bootstrap_text(text);
    let _repo = solen_app::parse_github_repository(text);
    let _redacted = solen_app::redact::redact_text(text);
});
