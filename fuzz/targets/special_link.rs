//! 迅雷（thunder://）、快车（flashget://）、QQ 旋风（qqdl://）专用编码链接解析：怎么写都不 panic。

#![no_main]

libfuzzer_sys::fuzz_target!(|text: &str| {
    let _ = solen_app::special_link::unwrap(text);
    for prefix in ["thunder://", "flashget://", "qqdl://"] {
        let wrapped = format!("{prefix}{text}");
        let _ = solen_app::special_link::unwrap(&wrapped);
    }
});
