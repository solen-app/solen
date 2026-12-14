//! 磁力链接（含纯 InfoHash 识别）、.torrent 种子文件与续传数据 bencode 解析及纯 Rust DHT bencode 解码：怎么写都不 panic。

#![no_main]

use std::path::Path;

use hs_m3u8_core::Url;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    // 1. 纯 Rust DHT bencode 解码器
    solen_app::fuzz_bencode(data);

    // 2. libtorrent .torrent 种子 bencode 与续传数据解析
    if let Ok(resume) = solen_torrent::resume_from_torrent_file(data) {
        let _ = solen_torrent::describe(&resume);
        let _ = solen_app::TorrentInfo::of(&resume);
    }
    let _ = solen_torrent::describe(data);

    // 3. 磁力链接与纯 40 位十六进制 / 32 位 Base32 InfoHash 识别
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = solen_torrent::TorrentId::parse(text);
        let _ = solen_torrent::magnet_id(text);
        let magnet = format!("magnet:?xt=urn:btih:{text}");
        let _ = solen_torrent::magnet_id(&magnet);
        if let Ok(url) = Url::parse(text) {
            let _ = solen_app::magnet_info_hash(&url);
        }
        if let Ok(url) = Url::parse(&magnet) {
            let _ = solen_app::magnet_info_hash(&url);
        }
        let _ = solen_app::intake::split(text, Path::new("/downloads"));
    }
});
