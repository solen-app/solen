//! 控制协议的请求：信封与各方法的参数怎么写都不 panic。

#![no_main]

libfuzzer_sys::fuzz_target!(|text: &str| {
    hs_dlx_control::parses(text);
});
