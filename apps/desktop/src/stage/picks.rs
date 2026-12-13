//! 等用户的任务在舞台上的选择：选了哪一档、哪条音轨、哪种输出、哪些文件、哪条流、保存到哪。交给服务之前只在界面里，
//! 由主窗口按任务记着；「开始」时照它得出交给服务的 [`Answer`]。

use std::path::PathBuf;

use hs_m3u8_core::Probe;
use hs_m3u8_core::hls::Preference;
use solen_app::{Answer, Offer, OutputKind, Recognized, StreamOption};

/// 一个等用户的任务此刻的选择。
#[derive(Debug, Clone, PartialEq)]
pub struct Picks {
    /// 做这些选择时任务进入等用户的先后（[`crate::tasks::Row::since`]）：任务回到准备中再停下（换了请求头、选了流之后
    /// 再选画质）时可选项换了，这份选择随之作废
    pub since: u64,
    /// HLS：选中的变体在 `MasterInfo::variants` 里的下标；网页视频：选中的画质在可选项里的下标；网页里找到的流：第几条
    pub tier: usize,
    /// HLS：选中的音频在 `MasterInfo::audio` 里的下标；None 为来源的默认
    pub audio: Option<usize>,
    pub output: OutputKind,
    /// HLS / DASH：仅提取原音轨（`.m4a`）；为真时 `output` 恒为 [`OutputKind::Mp4`]
    pub audio_only: bool,
    /// 种子：与 `TorrentInfo::files` 一一对应，要下
    pub wanted: Vec<bool>,
    /// 种子：交给 PikPak 云离线（整个种子），而不是本机 BT
    pub cloud: bool,
    /// 保存目录（绝对路径）
    pub folder: PathBuf,
}

/// 用户在舞台上点的一下。
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Tier(usize),
    Audio(usize),
    Output(OutputKind),
    AudioOnly,
    /// 勾上或去掉种子里第几个文件（在 `TorrentInfo::files` 里的位置）
    File(usize),
    /// 全选（true）或全不选
    AllFiles(bool),
    Cloud(bool),
    Folder(PathBuf),
}

impl Picks {
    /// 可选项 `offer` 的默认选择，存到 `folder`：HLS 为探测时按来源的偏好选中的那一档（最高画质）与来源默认的音频，
    /// 网页视频为排在第一的画质，流为第一条探测成功的，种子为全部文件。
    pub fn new(offer: &Offer, since: u64, folder: PathBuf) -> Picks {
        let tier = match offer {
            Offer::Quality { probe, .. } => probe
                .master
                .as_ref()
                .map_or(0, |master| master.selected.variant.index),
            Offer::WebQuality(resolved) => resolved.preferred,
            Offer::Streams(streams) => streams
                .iter()
                .position(|stream| {
                    stream
                        .probed
                        .as_ref()
                        .is_ok_and(solen_app::StreamMedia::auto_adoptable)
                })
                .or_else(|| streams.iter().position(|stream| stream.probed.is_ok()))
                .unwrap_or(0),
            Offer::Files { .. }
            | Offer::Confirm(_)
            | Offer::Components(_)
            | Offer::Duplicate(_)
            | Offer::Page(_)
            | Offer::Browsing(_) => 0,
        };
        let wanted = match offer {
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => {
                vec![true; info.files.len()]
            }
            _ => Vec::new(),
        };
        Picks {
            since,
            tier,
            audio: None,
            output: OutputKind::Mp4,
            audio_only: false,
            wanted,
            cloud: false,
            folder,
        }
    }

    /// 照 `pick` 改；对 `offer` 不适用的（下标越界、可选项里没有音轨）不改。
    pub fn apply(&mut self, pick: Pick, offer: &Offer) {
        match pick {
            Pick::Tier(tier) if tier < tiers(offer) => {
                self.tier = tier;
                // 换了变体、音频组跟着换了时回到来源默认的音频
                if let Offer::Quality { probe, .. } = offer
                    && let Some(master) = &probe.master
                    && let Some(audio) = self.audio
                    && Some(&master.audio[audio].group)
                        != master.variants[tier].audio_group.as_ref()
                {
                    self.audio = None;
                }
            }
            Pick::Audio(audio) => {
                if let Offer::Quality { probe, .. } = offer
                    && let Some(master) = &probe.master
                    && audio < master.audio.len()
                {
                    self.audio = Some(audio);
                }
            }
            Pick::Output(output) => {
                self.output = output;
                self.audio_only = false;
            }
            Pick::AudioOnly => {
                self.output = OutputKind::Mp4;
                self.audio_only = true;
            }
            Pick::File(at) => {
                if let Some(wanted) = self.wanted.get_mut(at) {
                    *wanted = !*wanted;
                }
            }
            Pick::AllFiles(all) => self.wanted.fill(all),
            Pick::Cloud(cloud) => self.cloud = cloud,
            Pick::Folder(folder) => self.folder = folder,
            Pick::Tier(_) => {}
        }
    }

    /// 网页里找到的流 `streams` 里选中的那条能不能用：没探测成的不能选。
    pub fn stream_usable_in(&self, streams: &[StreamOption]) -> bool {
        streams
            .get(self.tier)
            .is_some_and(|stream| stream.probed.is_ok())
    }

    /// 交给服务的回答；还不能开始时为原因（一个文件也没选、选的流没探测成）。交给 PikPak 云离线不经回答（见
    /// [`Picks::cloud`]），等用户在网页上的没有回答：调用方不对这两种调用。
    pub fn answer(&self, offer: &Offer) -> Result<Answer, &'static str> {
        let folder = self.folder.clone();
        Ok(match offer {
            Offer::Quality { probe, .. } => Answer::Hls {
                preference: self.preference(probe)?,
                output: self.output,
                audio_only: self.audio_only,
                folder,
            },
            Offer::WebQuality(_) => Answer::Web {
                choice: self.tier,
                folder,
            },
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => {
                let wanted: Vec<i32> = info
                    .files
                    .iter()
                    .zip(&self.wanted)
                    .filter(|(_, wanted)| **wanted)
                    .map(|(file, _)| file.index)
                    .collect();
                if wanted.is_empty() {
                    return Err(tr!(
                        "至少选择一个文件",
                        "至少選擇一個檔案",
                        "Select at least one file"
                    ));
                }
                Answer::Files { wanted, folder }
            }
            Offer::Confirm(Recognized::File(_)) => Answer::File { folder },
            Offer::Confirm(Recognized::Hls(probe)) => Answer::Hls {
                preference: self.preference(probe)?,
                output: self.output,
                audio_only: self.audio_only,
                folder,
            },
            Offer::Streams(streams) if self.stream_usable_in(streams) => Answer::Stream(self.tier),
            Offer::Streams(_) => {
                return Err(tr!(
                    "这条视频流无法使用",
                    "這條影音串流無法使用",
                    "This stream is unavailable"
                ));
            }
            Offer::Components(_) => Answer::Install,
            Offer::Duplicate(_) | Offer::Page(_) | Offer::Browsing(_) => {
                unreachable!("重名询问和等用户在网页上动手的没有通用回答，舞台不给「开始」")
            }
        })
    }

    /// HLS 的选轨：有主播放列表时按身份选中的变体与音频，否则来源本身。
    fn preference(&self, probe: &Probe) -> Result<Preference, &'static str> {
        solen_app::track_preference(probe, probe.master.as_ref().map(|_| self.tier), self.audio)
    }
}

/// `offer` 里可选的档数（[`Pick::Tier`] 的上限）。
fn tiers(offer: &Offer) -> usize {
    match offer {
        Offer::Quality { probe, .. } => probe.master.as_ref().map_or(0, |m| m.variants.len()),
        Offer::WebQuality(resolved) => resolved.choices.len(),
        Offer::Streams(streams) => streams.len(),
        Offer::Files { .. }
        | Offer::Confirm(_)
        | Offer::Components(_)
        | Offer::Duplicate(_)
        | Offer::Page(_)
        | Offer::Browsing(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use solen_app::{Answer, Offer, TorrentFile, TorrentInfo};

    use super::{Pick, Picks};

    /// 交给服务的是种子里的序号（不是在列表里的位置）；一个也没选时不能开始。
    #[test]
    fn wanted_files_answer_with_their_torrent_indices() {
        let file = |index, path: &str| TorrentFile {
            index,
            path: path.to_owned(),
            size: 10,
            wanted: true,
        };
        let offer = Offer::Files {
            info: Box::new(TorrentInfo {
                info_hash: "0".repeat(40),
                name: "pack".to_owned(),
                private: false,
                files: vec![
                    file(4, "pack/a.mkv"),
                    file(7, "pack/b.srt"),
                    file(9, "pack/c.txt"),
                ],
                done: 0,
                part_file: String::new(),
            }),
            pikpak: false,
        };
        let folder = PathBuf::from("/tmp/save");
        let mut picks = Picks::new(&offer, 1, folder.clone());
        picks.apply(Pick::File(1), &offer);
        assert_eq!(
            picks.answer(&offer),
            Ok(Answer::Files {
                wanted: vec![4, 9],
                folder: folder.clone()
            })
        );
        picks.apply(Pick::AllFiles(false), &offer);
        assert!(picks.answer(&offer).is_err());
        // 越界的点击不改选择
        picks.apply(Pick::File(3), &offer);
        assert_eq!(picks.wanted, [false, false, false]);
    }

    /// 选仅音频时输出切到 MP4 并标记 `audio_only`，改选其他输出时清除 `audio_only`。
    #[test]
    fn audio_only_pick_sets_mp4_and_resets_when_output_changes() {
        let probe = hs_m3u8_core::Probe {
            live: false,
            master: None,
            tracks: Vec::new(),
        };
        let offer = Offer::Confirm(solen_app::Recognized::Hls(Box::new(probe)));
        let folder = PathBuf::from("/tmp/save");
        let mut picks = Picks::new(&offer, 1, folder.clone());
        picks.apply(Pick::Output(solen_app::OutputKind::Hls), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Hls);
        assert!(!picks.audio_only);

        picks.apply(Pick::AudioOnly, &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Mp4);
        assert!(picks.audio_only);
        assert!(matches!(
            picks.answer(&offer),
            Ok(Answer::Hls {
                output: solen_app::OutputKind::Mp4,
                audio_only: true,
                ..
            })
        ));

        picks.apply(Pick::Output(solen_app::OutputKind::Both), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Both);
        assert!(!picks.audio_only);
    }
}
