//! 粘贴的文字：怎么写都不 panic（curl 命令、专用链接与磁力链接的解析都在里面）。

#![no_main]

use std::path::Path;

libfuzzer_sys::fuzz_target!(|text: &str| {
    // 收不收都行
    let _split = hs_dlx_app::intake::split(text, Path::new("/downloads"));
});
