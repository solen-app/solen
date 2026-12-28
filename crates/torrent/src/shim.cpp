#include "solen-torrent/src/shim.h"
#include "solen-torrent/src/lib.rs.h"

#include <algorithm>
#include <chrono>
#include <filesystem>
#include <optional>
#include <stdexcept>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#endif

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/fingerprint.hpp>
#include <libtorrent/hex.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/pread_disk_io.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/session_stats.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/write_resume_data.hpp>

namespace solen {

namespace {

std::string string_of(rust::Str text) { return std::string(text.data(), text.size()); }

// libtorrent 给的文字（种子名、文件路径、说明）不保证是 UTF-8（磁力链接的 dn、种子里的路径都是对方写的）：不是 UTF-8 的
// 字节换成替换字符
rust::String text_of(std::string const& text) { return rust::String::lossy(text); }

// 加入时定下的编号：有 v1 信息哈希时为它，否则为截到 20 字节的 v2 的，都写成十六进制
std::string canonical(lt::info_hash_t const& hashes) {
	return lt::aux::to_hex(hashes.has_v1() ? hashes.v1 : hashes.get(lt::protocol_version::V2));
}

// 本机每个监听地址都路由不到 tracker 时的说明
char const* const UNROUTABLE = "本机的网络地址都连不到它：本机没联网，或它只有另一种 IP 版本的地址（如只有 IPv6，而本机只连着 IPv4）";

bool skipped(lt::announce_infohash const& ih) { return ih.last_error == lt::errors::announce_skipped; }

// `entry` 在每个监听地址上都被跳过（路由不到），没有一次成功
bool skipped_everywhere(lt::announce_entry const& entry) {
	return !entry.endpoints.empty()
		&& std::all_of(entry.endpoints.begin(), entry.endpoints.end(), [](lt::announce_endpoint const& endpoint) {
			return std::none_of(endpoint.info_hashes.begin(), endpoint.info_hashes.end(),
					   [](lt::announce_infohash const& ih) { return ih.start_sent && ih.fails == 0; })
				&& std::any_of(endpoint.info_hashes.begin(), endpoint.info_hashes.end(), skipped);
		});
}

// `handle` 的 tracker；种子已移除完（它的事件还在队列里）时为空
std::vector<lt::announce_entry> trackers_of(lt::torrent_handle const& handle) {
	try {
		return handle.trackers();
	} catch (lt::system_error const& error) {
		if (error.code() == lt::errors::invalid_torrent_handle) return {};
		throw;
	}
}

// `id` 是 `hashes` 里 v1 或（截短的）v2 信息哈希的十六进制串
bool names(lt::info_hash_t const& hashes, std::string const& id) {
	return (hashes.has_v1() && lt::aux::to_hex(hashes.v1) == id)
		|| (hashes.has_v2() && lt::aux::to_hex(hashes.get(lt::protocol_version::V2)) == id);
}

// 照 `proxy` 设代理：节点、tracker 都经它，主机名由它解析；`host` 为空时不经代理
void set_proxy_of(lt::settings_pack& pack, SocksProxy const& proxy) {
	bool const on = !proxy.host.empty();
	bool const login = on && !proxy.username.empty();
	pack.set_int(lt::settings_pack::proxy_type,
		!on ? lt::settings_pack::none : login ? lt::settings_pack::socks5_pw : lt::settings_pack::socks5);
	pack.set_str(lt::settings_pack::proxy_hostname, std::string(proxy.host));
	pack.set_int(lt::settings_pack::proxy_port, proxy.port);
	pack.set_str(lt::settings_pack::proxy_username, std::string(proxy.username));
	pack.set_str(lt::settings_pack::proxy_password, std::string(proxy.password));
	pack.set_bool(lt::settings_pack::proxy_peer_connections, on);
	pack.set_bool(lt::settings_pack::proxy_tracker_connections, on);
	pack.set_bool(lt::settings_pack::proxy_hostnames, on);
}

lt::settings_pack settings_of(SessionConfig const& config) {
	lt::settings_pack pack;
	pack.set_str(lt::settings_pack::listen_interfaces, string_of(config.listen_interfaces));
	pack.set_bool(lt::settings_pack::enable_dht, config.dht);
	if (!config.dht_bootstrap_nodes.empty()) {
		pack.set_str(lt::settings_pack::dht_bootstrap_nodes, string_of(config.dht_bootstrap_nodes));
	}
	pack.set_bool(lt::settings_pack::enable_upnp, config.upnp);
	pack.set_bool(lt::settings_pack::enable_natpmp, config.natpmp);
	pack.set_bool(lt::settings_pack::enable_lsd, config.lsd);
	pack.set_str(lt::settings_pack::user_agent, string_of(config.user_agent));
	pack.set_str(lt::settings_pack::peer_fingerprint, string_of(config.peer_fingerprint));
	pack.set_int(lt::settings_pack::upload_rate_limit, config.upload_limit);
	pack.set_int(lt::settings_pack::download_rate_limit, config.download_limit);
	set_proxy_of(pack, config.proxy);
	// 协议加密：两个方向都允许，优先加密，对方只会明文时照样连
	pack.set_int(lt::settings_pack::out_enc_policy, lt::settings_pack::pe_enabled);
	pack.set_int(lt::settings_pack::in_enc_policy, lt::settings_pack::pe_enabled);
	pack.set_int(lt::settings_pack::allowed_enc_level, lt::settings_pack::pe_both);
	pack.set_bool(lt::settings_pack::prefer_rc4, true);
	// 关会话时向 tracker 报告停止最多等这么久（秒）：释放会话要等它，默认 5 秒，退出应用时界面一直等着
	pack.set_int(lt::settings_pack::stop_tracker_timeout, 2);
	// 显式指定端口时不静默顺延或回退到系统临时端口（传入 0 首次自动分配端口时不受影响）
	pack.set_int(lt::settings_pack::max_retry_port_bind, 0);
	pack.set_bool(lt::settings_pack::listen_system_port_fallback, false);
	// 节点连接与断流重连调优：容忍更多偶发失败并加快重连与超时切换
	pack.set_int(lt::settings_pack::max_failcount, 8);
	pack.set_int(lt::settings_pack::min_reconnect_time, 20);
	pack.set_int(lt::settings_pack::peer_connect_timeout, 10);
	// 限制磁盘写队列、校验内存与发送缓冲水位，避免高速下载或长时做种时进程内存无界增长
	pack.set_int(lt::settings_pack::max_queued_disk_bytes, 32 * 1024 * 1024);
	pack.set_int(lt::settings_pack::checking_mem_usage, 2048);
	pack.set_int(lt::settings_pack::file_pool_size, 40);
	pack.set_int(lt::settings_pack::send_buffer_watermark, 1 * 1024 * 1024);
	pack.set_int(lt::settings_pack::send_buffer_low_watermark, 256 * 1024);
	pack.set_bool(lt::settings_pack::enable_outgoing_utp, config.outgoing_utp);
	// 每层及同层所有 tracker 均通告：补的公共 tracker 与多 tracker 种子同时生效，不因单个 tracker 成功而跳过其余
	pack.set_bool(lt::settings_pack::announce_to_all_tiers, true);
	pack.set_bool(lt::settings_pack::announce_to_all_trackers, true);
	// 只要出错、状态、存储与端口映射的事件：tracker 与节点的事件量大；诊断要的统计另由 post_session_stats 要（它的事件
	// 不受这个设置管）
	pack.set_int(lt::settings_pack::alert_mask,
		static_cast<int>(static_cast<std::uint32_t>(lt::alert_category::error
			| lt::alert_category::status
			| lt::alert_category::storage
			| lt::alert_category::port_mapping)));
	return pack;
}

Alert alert_of(AlertKind kind, lt::alert const& alert, std::string const& torrent) {
	Alert out;
	out.kind = kind;
	out.torrent = rust::String(torrent);
	out.message = text_of(alert.message());
	return out;
}

// 按已选文件计算并设置首尾块优先级（每个已选非空文件首尾各优先约 2 MiB，至少首尾各 1 块，最多占该文件块数的 1/4）
void apply_first_last(lt::torrent_handle const& h, bool enabled) {
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	if (!info) return;
	lt::file_storage const& layout = info->layout();
	int const num_pieces = layout.num_pieces();
	if (num_pieces <= 0) return;
	int const piece_len = layout.piece_length();
	std::vector<lt::download_priority_t> const file_prios = h.get_file_priorities();
	std::vector<lt::download_priority_t> piece_prios(std::size_t(num_pieces), lt::dont_download);
	auto const file_wanted = [&](lt::file_index_t const i) {
		if (layout.pad_file_at(i)) return false;
		auto const idx = std::size_t(static_cast<int>(i));
		return idx >= file_prios.size() || file_prios[idx] != lt::dont_download;
	};
	for (lt::file_index_t const i : layout.file_range()) {
		if (!file_wanted(i) || layout.file_size(i) <= 0) continue;
		int const first = static_cast<int>(layout.piece_index_at_file(i));
		int const last = static_cast<int>(layout.last_piece_index_at_file(i));
		for (int p = first; p <= last && p < num_pieces; ++p) {
			if (piece_prios[std::size_t(p)] == lt::dont_download) {
				piece_prios[std::size_t(p)] = lt::default_priority;
			}
		}
	}
	if (enabled) {
		constexpr std::int64_t TARGET_EDGE_BYTES = 2 * 1024 * 1024;
		int const by_bytes = piece_len > 0
			? static_cast<int>((TARGET_EDGE_BYTES + piece_len - 1) / piece_len)
			: 1;
		for (lt::file_index_t const i : layout.file_range()) {
			if (!file_wanted(i) || layout.file_size(i) <= 0) continue;
			int const first = static_cast<int>(layout.piece_index_at_file(i));
			int const last = static_cast<int>(layout.last_piece_index_at_file(i));
			int const count = last - first + 1;
			int const edge = std::max(1, std::min(by_bytes, std::max(1, count / 4)));
			int const head_end = std::min(last, first + edge - 1);
			int const tail_start = std::max(first, last - edge + 1);
			for (int p = first; p <= head_end && p < num_pieces; ++p) {
				piece_prios[std::size_t(p)] = lt::top_priority;
			}
			for (int p = tail_start; p <= last && p < num_pieces; ++p) {
				piece_prios[std::size_t(p)] = lt::top_priority;
			}
		}
	}
	h.prioritize_pieces(piece_prios);
}

std::vector<lt::download_priority_t> build_file_priorities(
	lt::file_storage const& layout, rust::Slice<std::int32_t const> wanted) {
	if (wanted.empty()) throw std::invalid_argument("至少选择一个要下载的文件");
	std::vector<lt::download_priority_t> priorities(std::size_t(layout.num_files()), lt::dont_download);
	for (std::int32_t const index : wanted) {
		if (index < 0 || index >= layout.num_files() || layout.pad_file_at(lt::file_index_t(index))) {
			throw std::invalid_argument("没有这个文件：" + std::to_string(index));
		}
		priorities[std::size_t(index)] = lt::default_priority;
	}
	return priorities;
}

} // namespace

namespace {

// 会话的参数：`config.state` 为上次 session_state() 写出的（只取 DHT 的状态），空时从头开始；设置一律取 `config`
lt::session_params params_of(SessionConfig const& config) {
	lt::session_params params;
	if (!config.state.empty()) {
		params = lt::read_session_params(
			lt::span<char const>(reinterpret_cast<char const*>(config.state.data()), static_cast<std::ptrdiff_t>(config.state.size())),
			lt::session::save_dht_state);
	}
	params.settings = settings_of(config);
	// 使用多线程 pread/pwrite 磁盘后端而非默认 mmap_disk_io，避免 64 位 Windows 上大文件映射页长期滞留进程工作集
	params.disk_io_constructor = lt::pread_disk_io_constructor;
	return params;
}

lt::span<char const> bytes_of(rust::Slice<std::uint8_t const> data) {
	return lt::span<char const>(reinterpret_cast<char const*>(data.data()), static_cast<std::ptrdiff_t>(data.size()));
}

rust::Vec<std::uint8_t> bytes_out(std::vector<char> const& data) {
	rust::Vec<std::uint8_t> out;
	out.reserve(data.size());
	for (char c : data) out.push_back(static_cast<std::uint8_t>(c));
	return out;
}

} // namespace

Session::Session(SessionConfig const& config)
	: m_session(params_of(config))
{}

std::unique_ptr<Session> new_session(SessionConfig const& config) {
	return std::make_unique<Session>(config);
}

rust::String Session::add(lt::add_torrent_params params, std::string const& id, rust::Str save_path) const {
	params.save_path = string_of(save_path);
	// 排队、开停由应用决定，libtorrent 不自动开停（默认的标志是「暂停 + 自动管理」，由它来开）；已在会话里的报错，不返回
	// 原有的那个
	params.flags &= ~lt::torrent_flags::auto_managed;
	params.flags |= lt::torrent_flags::duplicate_is_error;
	std::lock_guard<std::mutex> lock(m_mutex);
	if (still_removing(id)) throw std::invalid_argument("这个种子还在移除中，移除完才能再加：" + id);
	lt::torrent_handle h = m_session.add_torrent(std::move(params));
	m_handles[id] = h;
	m_ids[h] = id;
	m_added_trackers.erase(id);
	m_flush_requests.erase(id);
	m_seed_flushed.erase(id);
	m_seed_flush_triggered.erase(id);
	m_seed_awaiting_flush.erase(id);
	return rust::String(id);
}

lt::torrent_handle Session::handle(rust::Str id) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_handles.find(string_of(id));
	if (found == m_handles.end()) throw std::invalid_argument("没有这个种子：" + string_of(id));
	return found->second;
}

std::string Session::id_of(lt::torrent_handle const& handle) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_ids.find(handle);
	if (found == m_ids.end()) throw std::logic_error("事件里的种子不是经这个会话加入的");
	return found->second;
}

rust::String magnet_id(rust::Str uri) {
	return rust::String(canonical(lt::parse_magnet_uri(string_of(uri)).info_hashes));
}

rust::String Session::add_magnet(rust::Str uri, rust::Str save_path) const {
	lt::add_torrent_params params = lt::parse_magnet_uri(string_of(uri));
	// 不暂停（连节点、取种子信息），但只上传不下载：选好文件后 start 才开始下
	params.flags &= ~lt::torrent_flags::paused;
	params.flags |= lt::torrent_flags::upload_mode;
	std::string const id = canonical(params.info_hashes);
	return add(std::move(params), id, save_path);
}

rust::String Session::add_resume(rust::Slice<std::uint8_t const> resume, rust::Str id, rust::Str save_path,
	AddOptions const& options) const {
	lt::add_torrent_params params = lt::read_resume_data(bytes_of(resume));
	lt::info_hash_t const hashes = params.ti ? params.ti->info_hashes() : params.info_hashes;
	std::string const expected = string_of(id);
	if (!names(hashes, expected)) throw std::invalid_argument("续传数据不是这个种子的：" + expected);
	if (!options.trust_pieces) {
		// 没有已有块的记录时，libtorrent 发现磁盘上有这个种子的文件就整体校验（pread_disk_io.cpp 与 mmap_disk_io.cpp 的
		// do_check_fastresume）
		params.have_pieces.clear();
		params.verified_pieces.clear();
		params.unfinished_pieces.clear();
		params.flags &= ~lt::torrent_flags::seed_mode;
	}
	// 写盘出错时 libtorrent 改成的只上传随续传数据存下，再加入即是要再试；做种时另要只上传
	if (options.upload_only) {
		params.flags |= lt::torrent_flags::upload_mode;
	} else {
		params.flags &= ~lt::torrent_flags::upload_mode;
	}
	if (options.paused) {
		params.flags |= lt::torrent_flags::paused;
	} else {
		params.flags &= ~lt::torrent_flags::paused;
	}
	if (options.sequential) {
		params.flags |= lt::torrent_flags::sequential_download;
	} else {
		params.flags &= ~lt::torrent_flags::sequential_download;
	}
	if (!options.prioritize_first_last) {
		// 关闭首尾块优先时清除续传数据中残留的 piece_priorities，让 libtorrent 按 file_priorities 重建默认优先级
		params.piece_priorities.clear();
	}
	// 私有种子严格禁用 DHT / PEX / LSD，防止从非官方渠道泄露或拉取节点
	if (params.ti && params.ti->priv()) {
		params.flags |= lt::torrent_flags::disable_dht | lt::torrent_flags::disable_pex | lt::torrent_flags::disable_lsd;
	}
	rust::String added = add(std::move(params), expected, save_path);
	if (options.prioritize_first_last) {
		apply_first_last(handle(id), true);
	}
	return added;
}

bool Session::removing(rust::Str id) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	return still_removing(string_of(id));
}

void Session::mark_lost() const {
	std::lock_guard<std::mutex> lock(m_mutex);
	for (auto& entry : m_removing) entry.second.lost = true;
	// 丢事件可能丢掉 cache_flushed_alert，清空已触发标记让后续 have_piece 可自动补发 flush_cache 自愈
	m_seed_flush_triggered.clear();
}

bool Session::current(std::string const& id, lt::torrent_handle const& handle) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto const live = m_handles.find(id);
	if (live != m_handles.end() && live->second == handle) return true;
	auto const leaving = m_removing.find(id);
	return leaving != m_removing.end() && leaving->second.handle == handle;
}

bool Session::still_removing(std::string const& id) const {
	auto found = m_removing.find(id);
	if (found == m_removing.end()) return false;
	if (!found->second.lost || found->second.handle.is_valid()) return true;
	m_removing.erase(found);
	m_added_trackers.erase(id);
	m_flush_requests.erase(id);
	m_seed_flushed.erase(id);
	m_seed_flush_triggered.erase(id);
	m_seed_awaiting_flush.erase(id);
	return false;
}

void Session::start(rust::Str id) const { handle(id).unset_flags(lt::torrent_flags::upload_mode); }

void Session::flush(rust::Str id) const {
	// 与 remove 同一把锁：两者按调用的先后交给网络线程，先交的写盘在种子移除前做完、照样报来
	std::lock_guard<std::mutex> lock(m_mutex);
	std::string const key = string_of(id);
	auto found = m_handles.find(key);
	if (found == m_handles.end()) throw std::invalid_argument("没有这个种子：" + key);
	// 没有种子信息时还没有存储，libtorrent 不发写完的事件
	if (!found->second.torrent_file()) throw std::invalid_argument("还没有种子信息，没有要写到磁盘的：" + key);
	found->second.flush_cache();
	++m_flush_requests[key];
}

bool Session::flush_requested(std::string const& id) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_flush_requests.find(id);
	if (found == m_flush_requests.end()) return false;
	if (--found->second == 0) m_flush_requests.erase(found);
	return true;
}

rust::Vec<std::uint8_t> Session::session_state() const {
	return bytes_out(lt::write_session_params_buf(m_session.session_state(lt::session::save_dht_state)));
}

Status Session::status(rust::Str id) const {
	lt::torrent_handle h = handle(id);
	lt::torrent_status s = h.status(lt::torrent_handle::query_pieces | lt::torrent_handle::query_name);
	Status out;
	out.state = static_cast<std::uint8_t>(s.state);
	out.progress_ppm = s.progress_ppm;
	out.has_metadata = s.has_metadata;
	out.paused = static_cast<bool>(s.flags & lt::torrent_flags::paused);
	out.held = static_cast<bool>(s.flags & lt::torrent_flags::upload_mode);
	out.sequential = static_cast<bool>(s.flags & lt::torrent_flags::sequential_download);
	out.name = text_of(s.name);
	out.total_wanted = s.total_wanted;
	out.total_wanted_done = s.total_wanted_done;
	out.all_time_upload = s.all_time_upload;
	out.finished_seconds = s.finished_duration.count();
	out.finished = s.is_finished;
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	out.private_torrent = info && info->priv();
	out.swarm_seeds = s.num_complete;
	out.swarm_leechers = s.num_incomplete;
	out.downloaded = s.total_payload_download;
	out.download_rate = s.download_payload_rate;
	out.upload_rate = s.upload_payload_rate;
	out.peers = s.num_peers;
	out.seeds = s.num_seeds;
	out.error = text_of(s.errc ? s.errc.message() : std::string());
	// 要下的块（选了的文件所在的块），其中能凑齐的：自己已有的，或在线的节点里至少有一个有的
	std::vector<int> availability;
	std::vector<lt::download_priority_t> priorities;
	if (s.has_metadata) {
		h.piece_availability(availability);
		priorities = h.get_piece_priorities();
	}
	std::int32_t wanted = 0;
	std::int32_t reachable = 0;
	for (std::size_t i = 0; i < priorities.size() && i < std::size_t(s.pieces.size()); ++i) {
		if (priorities[i] == lt::dont_download) continue;
		++wanted;
		bool const available = i < availability.size() && availability[i] > 0;
		if (s.pieces.get_bit(lt::piece_index_t(static_cast<int>(i))) || available) ++reachable;
	}
	out.pieces = wanted;
	out.reachable_pieces = reachable;
	return out;
}

void Session::connect_peer(rust::Str id, rust::Str ip, std::uint16_t port) const {
	boost::system::error_code ec;
	auto address = boost::asio::ip::make_address(string_of(ip), ec);
	if (ec) throw std::invalid_argument("不是 IP 地址：" + string_of(ip));
	handle(id).connect_peer(lt::tcp::endpoint(address, port));
}

void Session::pause(rust::Str id) const { handle(id).pause(lt::torrent_handle::graceful_pause); }

void Session::resume(rust::Str id) const { handle(id).resume(); }

void Session::remove(rust::Str id, Removal removal) const {
	// 整个过程持有锁：别的线程不能在这期间加入同一个种子
	std::lock_guard<std::mutex> lock(m_mutex);
	std::string const key = string_of(id);
	auto found = m_handles.find(key);
	if (found == m_handles.end()) throw std::invalid_argument("没有这个种子：" + key);
	lt::remove_flags_t flags{};
	if (removal == Removal::Files) flags = lt::session::delete_files;
	m_session.remove_torrent(found->second, flags);
	// 删文件时 libtorrent 另发删的结果（torrent.cpp 的 on_files_deleted）
	m_removing[key] = Removing{found->second, false, flags != lt::remove_flags_t{}, false, false};
	m_handles.erase(found);
}

void Session::removed(std::string const& id, bool files_settled) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_removing.find(id);
	if (found == m_removing.end()) return;
	Removing& removing = found->second;
	if (files_settled) {
		removing.files_settled = true;
	} else {
		removing.removed = true;
	}
	// 移除的事件与（要删文件时）删的结果都来了才算移除完，两者先后不定
	if (removing.removed && (!removing.deleting || removing.files_settled)) {
		m_removing.erase(found);
		m_added_trackers.erase(id);
		m_flush_requests.erase(id);
		m_seed_flushed.erase(id);
		m_seed_flush_triggered.erase(id);
		m_seed_awaiting_flush.erase(id);
	}
}

void Session::save_resume_data(rust::Str id) const {
	handle(id).save_resume_data(lt::torrent_handle::save_info_dict);
}

std::uint16_t Session::listen_port() const { return m_session.listen_port(); }

NetworkStatus Session::network() const {
	std::lock_guard<std::mutex> lock(m_network_mutex);
	NetworkStatus out;
	out.listen_port = m_session.listen_port();
	std::string combined;
	for (auto const& entry : m_network.listen_errors) {
		if (entry.second.empty()) continue;
		if (!combined.empty()) combined += "；";
		combined += entry.second;
	}
	out.listen_error = text_of(combined);
	out.upnp_tcp_port = m_network.upnp_tcp_port;
	out.upnp_udp_port = m_network.upnp_udp_port;
	out.upnp_error = text_of(m_network.upnp_error);
	out.natpmp_tcp_port = m_network.natpmp_tcp_port;
	out.natpmp_udp_port = m_network.natpmp_udp_port;
	out.natpmp_error = text_of(m_network.natpmp_error);
	out.dht_nodes = m_network.dht_nodes;
	out.incoming = m_network.incoming;
	out.proxy_error = text_of(m_network.proxy_error);
	return out;
}

void Session::request_stats() const { m_session.post_session_stats(); }

rust::Vec<TrackerState> Session::trackers(rust::Str id) const {
	rust::Vec<TrackerState> out;
	std::string const key = string_of(id);
	for (lt::announce_entry const& entry : handle(id).trackers()) {
		TrackerState state;
		state.url = text_of(entry.url);
		state.added = added_tracker(key, entry.url);
		state.working = false;
		state.updating = false;
		state.seeds = -1;
		state.leechers = -1;
		// 各监听地址（IPv4、IPv6、回环）各通告一次，每次 v1 与 v2 各一：有一次成功就算正常；每个地址都失败过才算连不上
		// （路由不到 tracker 的地址立即以跳过失败，别的还在等）；人数取最多的。说明取第一条不是跳过的（回环地址对任何
		// 外面的 tracker 都跳过，它的说明会盖住真正的原因），每个地址都被跳过时为 UNROUTABLE
		bool every_endpoint_failed = !entry.endpoints.empty();
		std::string message;
		for (lt::announce_endpoint const& endpoint : entry.endpoints) {
			bool endpoint_failed = false;
			for (lt::announce_infohash const& ih : endpoint.info_hashes) {
				if (ih.start_sent && ih.fails == 0) state.working = true;
				if (ih.fails > 0) endpoint_failed = true;
				if (ih.updating) state.updating = true;
				state.seeds = std::max(state.seeds, ih.scrape_complete);
				state.leechers = std::max(state.leechers, ih.scrape_incomplete);
				std::string const said = !ih.message.empty() ? ih.message
					: ih.last_error ? ih.last_error.message() : std::string();
				if (message.empty() && !skipped(ih)) message = said;
			}
			if (!endpoint_failed) every_endpoint_failed = false;
		}
		state.unroutable = message.empty() && skipped_everywhere(entry);
		state.message = text_of(state.unroutable ? std::string(UNROUTABLE) : message);
		state.failed = !state.working && every_endpoint_failed;
		out.push_back(std::move(state));
	}
	return out;
}

std::uint32_t Session::add_trackers(rust::Str id, rust::Slice<rust::String const> urls) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	std::string const key = string_of(id);
	auto found = m_handles.find(key);
	if (found == m_handles.end()) throw std::invalid_argument("没有这个种子：" + key);
	// 已解析的私有种子（priv=1）在底层硬拒绝追加任何公共 tracker；尚未取得元数据的磁力链接由业务层按是否自带 tracker 决定
	std::shared_ptr<lt::torrent_info const> const info = found->second.torrent_file();
	if (info && info->priv()) return 0;
	std::vector<lt::announce_entry> const present = found->second.trackers();
	// 补在已有的之后，各占一层（层号最大 255，超出的同在 255 层）
	int tier = 0;
	for (lt::announce_entry const& entry : present) tier = std::max(tier, int(entry.tier) + 1);
	std::set<std::string>& added = m_added_trackers[key];
	std::uint32_t count = 0;
	for (rust::String const& url : urls) {
		std::string const text(url.data(), url.size());
		bool const has = added.count(text) > 0 || std::any_of(present.begin(), present.end(),
			[&](lt::announce_entry const& entry) { return entry.url == text; });
		if (has) continue;
		lt::announce_entry entry(text);
		entry.tier = static_cast<std::uint8_t>(std::min(tier, 255));
		found->second.add_tracker(entry);
		added.insert(text);
		++count;
		++tier;
	}
	return count;
}

rust::Vec<FileEntry> Session::files(rust::Str id) const {
	lt::torrent_handle const h = handle(id);
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	if (!info) throw std::invalid_argument("还没有种子信息");
	lt::file_storage const& layout = info->layout();
	std::vector<std::int64_t> progress;
	h.file_progress(progress, lt::torrent_handle::piece_granularity);
	std::vector<lt::download_priority_t> const prios = h.get_file_priorities();
	rust::Vec<FileEntry> out;
	std::optional<lt::piece_index_t> previous_end;
	for (lt::file_index_t const i : layout.file_range()) {
		if (layout.pad_file_at(i)) continue;
		auto const idx = std::size_t(static_cast<int>(i));
		FileEntry entry;
		entry.index = static_cast<std::int32_t>(i);
		entry.path = text_of(layout.file_path(i));
		entry.size = layout.file_size(i);
		entry.done = idx < progress.size() ? progress[idx] : 0;
		entry.wanted = idx >= prios.size() || prios[idx] != lt::dont_download;
		entry.shares_previous_piece = entry.size > 0 && previous_end == layout.piece_index_at_file(i);
		if (entry.size > 0) previous_end = layout.last_piece_index_at_file(i);
		out.push_back(std::move(entry));
	}
	return out;
}

void Session::set_wanted_files(rust::Str id, rust::Slice<std::int32_t const> wanted) const {
	lt::torrent_handle const h = handle(id);
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	if (!info) throw std::invalid_argument("还没有种子信息");
	std::vector<lt::download_priority_t> priorities = build_file_priorities(info->layout(), wanted);
	h.prioritize_files(priorities);
	std::lock_guard<std::mutex> lock(m_mutex);
	std::string const key = string_of(id);
	auto const found = m_handles.find(key);
	if (found != m_handles.end() && found->second == h) {
		m_seed_flushed.erase(key);
		m_seed_flush_triggered.erase(key);
		m_seed_awaiting_flush.erase(key);
	}
}

void Session::set_sequential(rust::Str id, bool enabled) const {
	lt::torrent_handle const h = handle(id);
	if (enabled) {
		h.set_flags(lt::torrent_flags::sequential_download);
	} else {
		h.unset_flags(lt::torrent_flags::sequential_download);
	}
}

void Session::set_prioritize_first_last(rust::Str id, bool enabled) const {
	apply_first_last(handle(id), enabled);
}

FilePieceSpan Session::file_piece_span(rust::Str id, std::int32_t file_index) const {
	lt::torrent_handle const h = handle(id);
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	if (!info) throw std::invalid_argument("还没有种子信息");
	lt::file_storage const& layout = info->layout();
	if (file_index < 0 || file_index >= layout.num_files() || layout.pad_file_at(lt::file_index_t(file_index))) {
		throw std::invalid_argument("没有这个文件：" + std::to_string(file_index));
	}
	lt::file_index_t const idx(file_index);
	FilePieceSpan out;
	out.piece_length = layout.piece_length();
	out.file_offset = layout.file_offset(idx);
	out.file_size = layout.file_size(idx);
	out.first_piece = static_cast<std::int32_t>(layout.piece_index_at_file(idx));
	out.last_piece = static_cast<std::int32_t>(layout.last_piece_index_at_file(idx));
	out.path = text_of(layout.file_path(idx));
	return out;
}

bool Session::have_piece(rust::Str id, std::int32_t piece) const {
	if (piece < 0) return false;
	lt::torrent_handle const h = handle(id);
	lt::piece_index_t const pi(piece);
	if (!h.have_piece(pi)) return false;
	// libtorrent 的 have_piece 在分片通过哈希校验时即置真，在 pread_disk_io 下其 block 可能仍在内存写暂存区尚未落盘；
	// 尚未 piece_flushed 的分片仍留在 piece_picker 下载队列中。直接读盘前须确认已移出队列，再复查一次 have_piece
	// 以排除写盘失败回滚的窗口。仅读取按值拷贝的 piece_index，不解引用会话共享的 block_info 指针。
	std::vector<lt::partial_piece_info> queue;
	h.get_download_queue(queue);
	for (lt::partial_piece_info const& entry : queue) {
		if (entry.piece_index == pi) return false;
	}
	// 全部分片通过内存校验进入 seeding 后，libtorrent 的 torrent::completed() 会立即销毁 piece_picker，导致
	// get_download_queue() 返回空，但 pread_disk_io 的后台写盘（torrent::finished() 派发的 async_release_files）
	// 可能尚未完成，直接读盘在 Windows NTFS 上会读到稀疏文件的全 0 空洞。须待 cache_flushed_alert 确认落盘后放行。
	lt::torrent_status const st = h.status(lt::status_flags_t{});
	if (st.is_seeding) {
		std::string const key = string_of(id);
		std::lock_guard<std::mutex> lock(m_mutex);
		if (m_seed_flushed.count(key) == 0) {
			auto const found = m_handles.find(key);
			if (found != m_handles.end() && found->second == h && m_seed_flush_triggered.insert(key).second) {
				m_seed_awaiting_flush.insert(key);
				found->second.flush_cache();
			}
			return false;
		}
	}
	return h.have_piece(pi);
}

void Session::prioritize_range(
	rust::Str id, std::int32_t file_index, std::int64_t byte_offset, std::int64_t byte_len) const {
	if (byte_offset < 0 || byte_len <= 0) return;
	lt::torrent_handle const h = handle(id);
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	if (!info) return;
	lt::file_storage const& layout = info->layout();
	if (file_index < 0 || file_index >= layout.num_files() || layout.pad_file_at(lt::file_index_t(file_index))) {
		return;
	}
	lt::file_index_t const idx(file_index);
	std::int64_t const size = layout.file_size(idx);
	if (size <= 0 || byte_offset >= size) return;
	std::int64_t const piece_len = layout.piece_length();
	if (piece_len <= 0) return;
	std::int64_t const abs_start = layout.file_offset(idx) + byte_offset;
	std::int64_t const clamped_len = std::min(byte_len, size - byte_offset);
	std::int64_t const abs_end = abs_start + clamped_len - 1;
	int const num_pieces = layout.num_pieces();
	int const start_piece = static_cast<int>(abs_start / piece_len);
	int const end_piece = std::min(num_pieces - 1, static_cast<int>(abs_end / piece_len));
	// 对当前读取窗口设置递增时间紧迫度 deadline（最多 32 块），触发 libtorrent time-critical 优先拉取
	int const limit = std::min(end_piece, start_piece + 31);
	for (int p = start_piece; p <= limit; ++p) {
		lt::piece_index_t const pi(p);
		if (h.have_piece(pi)) continue;
		if (h.piece_priority(pi) == lt::dont_download) continue;
		int const deadline_ms = (p - start_piece) * 100;
		h.set_piece_deadline(pi, deadline_ms);
	}
}

bool Session::added_tracker(std::string const& id, std::string const& url) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_added_trackers.find(id);
	return found != m_added_trackers.end() && found->second.count(url) > 0;
}

bool Session::has_own_trackers_locked(std::string const& id, std::vector<lt::announce_entry> const& trackers) const {
	auto const found = m_added_trackers.find(id);
	return std::any_of(trackers.begin(), trackers.end(), [&](lt::announce_entry const& entry) {
		return found == m_added_trackers.end() || found->second.count(entry.url) == 0;
	});
}

void Session::drop_added_trackers(std::string const& id, lt::add_torrent_params& params) const {
	std::lock_guard<std::mutex> lock(m_mutex);
	auto found = m_added_trackers.find(id);
	if (found == m_added_trackers.end() || found->second.empty()) return;
	// torrent::write_resume_data 给每个 tracker 都写了层号，与 trackers 一一对应
	std::vector<std::string> trackers;
	std::vector<int> tiers;
	for (std::size_t i = 0; i < params.trackers.size(); ++i) {
		if (found->second.count(params.trackers[i]) > 0) continue;
		trackers.push_back(params.trackers[i]);
		tiers.push_back(params.tracker_tiers.at(i));
	}
	params.trackers = std::move(trackers);
	params.tracker_tiers = std::move(tiers);
}

void Session::set_proxy(SocksProxy const& proxy) const {
	lt::settings_pack pack;
	set_proxy_of(pack, proxy);
	m_session.apply_settings(std::move(pack));
	std::lock_guard<std::mutex> net(m_network_mutex);
	m_network.proxy_error.clear();
}


void Session::reconnect_proxy(SocksProxy const& proxy) const {
	// 只有代理的设置变了 libtorrent 才重连（设成同样的值不重连），而握手、认证被拒后它不再自己重试：先换成另一个端口
	// 再换回。代理类型不变，其间不会直连；两次之间发起的节点连接与 HTTP tracker 请求连到那个端口，失败后照常重试
	lt::settings_pack detour;
	detour.set_int(lt::settings_pack::proxy_port, proxy.port == 1 ? 2 : 1);
	m_session.apply_settings(std::move(detour));
	set_proxy(proxy);
}

void Session::set_upload_limit(std::int32_t bytes_per_second) const {
	lt::settings_pack pack;
	pack.set_int(lt::settings_pack::upload_rate_limit, bytes_per_second);
	m_session.apply_settings(std::move(pack));
}

void Session::set_download_limit(std::int32_t bytes_per_second) const {
	lt::settings_pack pack;
	pack.set_int(lt::settings_pack::download_rate_limit, bytes_per_second);
	m_session.apply_settings(std::move(pack));
}

void Session::set_torrent_download_limit(rust::Str id, std::int32_t bytes_per_second) const {
	// libtorrent 单种子限速 <= 0（-1）表示不限
	handle(id).set_download_limit(bytes_per_second <= 0 ? -1 : bytes_per_second);
}

void Session::set_listen_interfaces(rust::Str interfaces) const {
	lt::settings_pack pack;
	pack.set_str(lt::settings_pack::listen_interfaces, string_of(interfaces));
	m_session.apply_settings(std::move(pack));
	std::lock_guard<std::mutex> net(m_network_mutex);
	m_network.listen_errors.clear();
	m_network.upnp_tcp_port = 0;
	m_network.upnp_udp_port = 0;
	m_network.upnp_tcp_mapping.reset();
	m_network.upnp_udp_mapping.reset();
	m_network.upnp_error.clear();
	m_network.natpmp_tcp_port = 0;
	m_network.natpmp_udp_port = 0;
	m_network.natpmp_tcp_mapping.reset();
	m_network.natpmp_udp_mapping.reset();
	m_network.natpmp_error.clear();
}

void Session::set_dht_bootstrap_nodes(rust::Str nodes) const {
	lt::settings_pack pack;
	pack.set_str(lt::settings_pack::dht_bootstrap_nodes, string_of(nodes));
	m_session.apply_settings(std::move(pack));
}

void Session::set_outgoing_utp(bool enabled) const {
	lt::settings_pack pack;
	pack.set_bool(lt::settings_pack::enable_outgoing_utp, enabled);
	m_session.apply_settings(std::move(pack));
}

void Session::force_reannounce(rust::Str id, bool announce_dht_lsd) const {
	std::string const key = string_of(id);
	lt::torrent_handle h = handle(id);
	// 不带 ignore_min_interval，严格遵守 tracker 的 min_interval
	h.force_reannounce(0, -1, lt::reannounce_flags_t{});
	if (!announce_dht_lsd) return;
	std::shared_ptr<lt::torrent_info const> const info = h.torrent_file();
	// 私有种子及自带 tracker 且尚未取得元数据的磁力链接不触达 DHT / LSD；
	// 仅补入了公共 tracker 的裸磁力链接仍需继续通过 DHT / LSD 寻找节点
	bool allow_dht_lsd = false;
	if (info) {
		allow_dht_lsd = !info->priv();
	} else {
		std::vector<lt::announce_entry> const present = trackers_of(h);
		std::lock_guard<std::mutex> lock(m_mutex);
		allow_dht_lsd = !has_own_trackers_locked(key, present);
	}
	if (allow_dht_lsd) {
		h.force_dht_announce();
		h.force_lsd_announce();
	}
}

rust::Vec<Alert> Session::pop_alerts(std::uint32_t wait_ms) const {
	rust::Vec<Alert> out;
	std::lock_guard<std::mutex> lock(m_alerts_mutex);
	m_session.wait_for_alert(std::chrono::milliseconds(wait_ms));
	std::vector<lt::alert*> alerts;
	m_session.pop_alerts(&alerts);
	for (lt::alert* a : alerts) {
		// 只转现在登记的那一份的事件：事件丢了之后，移除完的种子可能在它的移除事件取走之前就算移除完、被再加入
		// （见 still_removing），那时取到的旧事件不该转给新加入的。加入失败的事件没有句柄，不查
		auto const* about = dynamic_cast<lt::torrent_alert const*>(a);
		bool const failed_add = lt::alert_cast<lt::add_torrent_alert>(a) && lt::alert_cast<lt::add_torrent_alert>(a)->error;
		if (about && !failed_add && !current(id_of(about->handle), about->handle)) continue;
		if (auto* added = lt::alert_cast<lt::add_torrent_alert>(a)) {
			if (added->error) {
				out.push_back(alert_of(AlertKind::AddFailed, *a, std::string()));
			} else {
				out.push_back(alert_of(AlertKind::Added, *a, id_of(added->handle)));
			}
		} else if (auto* t = lt::alert_cast<lt::metadata_received_alert>(a)) {
			if (auto const info = t->handle.torrent_file(); info && info->priv()) {
				t->handle.set_flags(lt::torrent_flags::disable_dht | lt::torrent_flags::disable_pex
					| lt::torrent_flags::disable_lsd);
			}
			out.push_back(alert_of(AlertKind::Metadata, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::torrent_finished_alert>(a)) {
			std::string const id = id_of(t->handle);
			{
				// 本轮完成事件入队早于随后的 async_release_files 刷盘完成；重置落盘确认并开始等待本轮 cache_flushed_alert
				std::lock_guard<std::mutex> lock(m_mutex);
				auto const found = m_handles.find(id);
				if (found != m_handles.end() && found->second == t->handle) {
					m_seed_flushed.erase(id);
					m_seed_flush_triggered.erase(id);
					m_seed_awaiting_flush.insert(id);
				}
			}
			out.push_back(alert_of(AlertKind::Finished, *a, id));
		} else if (auto* t = lt::alert_cast<lt::save_resume_data_alert>(a)) {
			std::string const id = id_of(t->handle);
			drop_added_trackers(id, t->params);
			Alert alert = alert_of(AlertKind::ResumeData, *a, id);
			alert.data = bytes_out(lt::write_resume_data_buf(t->params));
			out.push_back(std::move(alert));
		} else if (auto* t = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
			out.push_back(alert_of(AlertKind::ResumeDataFailed, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::cache_flushed_alert>(a)) {
			// libtorrent 在种子下完时也自己释放文件、发这个事件：仅在等待本轮落盘确认且仍为活跃 seeding 种子时记录已落盘
			std::string const id = id_of(t->handle);
			bool should_check_seeding = false;
			{
				std::lock_guard<std::mutex> lock(m_mutex);
				auto const found = m_handles.find(id);
				should_check_seeding = found != m_handles.end()
					&& found->second == t->handle
					&& m_seed_awaiting_flush.count(id) > 0;
			}
			if (should_check_seeding) {
				bool is_seeding = false;
				try {
					is_seeding = t->handle.status(lt::status_flags_t{}).is_seeding;
				} catch (lt::system_error const& e) {
					if (e.code() != lt::errors::invalid_torrent_handle) throw;
				}
				if (is_seeding) {
					std::lock_guard<std::mutex> lock(m_mutex);
					auto const found = m_handles.find(id);
					if (found != m_handles.end()
						&& found->second == t->handle
						&& m_seed_awaiting_flush.erase(id) > 0) {
						m_seed_flushed.insert(id);
					}
				}
			}
			if (flush_requested(id)) out.push_back(alert_of(AlertKind::CacheFlushed, *a, id));
		} else if (auto* t = lt::alert_cast<lt::file_prio_alert>(a)) {
			out.push_back(alert_of(AlertKind::FilePrio, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::fastresume_rejected_alert>(a)) {
			out.push_back(alert_of(AlertKind::ResumeRejected, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::torrent_error_alert>(a)) {
			// 操作系统报的错（读写、建目录、校验时读文件）即文件出错，其余为种子本身的（种子信息不对、内存不够等）
			bool const os = t->error.category() == boost::system::system_category()
				|| t->error.category() == boost::system::generic_category();
			out.push_back(alert_of(os ? AlertKind::FileError : AlertKind::TorrentError, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::file_error_alert>(a)) {
			out.push_back(alert_of(AlertKind::FileError, *a, id_of(t->handle)));
		} else if (auto* t = lt::alert_cast<lt::torrent_removed_alert>(a)) {
			std::string const id = id_of(t->handle);
			out.push_back(alert_of(AlertKind::Removed, *a, id));
			removed(id, false);
		} else if (auto* t = lt::alert_cast<lt::torrent_deleted_alert>(a)) {
			std::string const id = id_of(t->handle);
			out.push_back(alert_of(AlertKind::Deleted, *a, id));
			removed(id, true);
		} else if (auto* t = lt::alert_cast<lt::torrent_delete_failed_alert>(a)) {
			std::string const id = id_of(t->handle);
			out.push_back(alert_of(AlertKind::DeleteFailed, *a, id));
			removed(id, true);
		} else if (auto* t = lt::alert_cast<lt::tracker_error_alert>(a)) {
			// 跳过（announce_skipped）：这个监听地址路由不到 tracker（回环地址、只有 IPv4 的网络上的 IPv6 地址；HTTP 的
			// 在取网卡、UDP 的在解析时），别的地址照常通告，不算出错；每个地址都被跳过才报，说明为 UNROUTABLE。会话暂停、关闭时
			// 撤下的通告（bittorrent）也以跳过结束，不报
			bool const skip = t->error == lt::errors::announce_skipped;
			if (skip) {
				bool const unroutable = t->op == lt::operation_t::get_interface || t->op == lt::operation_t::hostname_lookup;
				std::vector<lt::announce_entry> const trackers = unroutable ? trackers_of(t->handle) : std::vector<lt::announce_entry>();
				std::string const url = t->tracker_url();
				bool const everywhere = std::any_of(trackers.begin(), trackers.end(),
					[&](lt::announce_entry const& entry) { return entry.url == url && skipped_everywhere(entry); });
				if (!everywhere) continue;
			}
			std::string const id = id_of(t->handle);
			bool const added = added_tracker(id, t->tracker_url());
			Alert alert = alert_of(added ? AlertKind::AddedTrackerError : AlertKind::TrackerError, *a, id);
			// tracker 回了 failure reason 时为它，别的（连不上、HTTP 状态不是 200 等）为错误说明
			std::string const said = t->error == lt::errors::tracker_failure ? std::string(t->failure_reason()) : t->error.message();
			alert.message = text_of(std::string(t->tracker_url()) + "：" + (skip ? std::string(UNROUTABLE) : said));
			out.push_back(std::move(alert));
		} else if (lt::alert_cast<lt::alerts_dropped_alert>(a)) {
			mark_lost();
			out.push_back(alert_of(AlertKind::AlertsDropped, *a, std::string()));
		} else if (auto* t = lt::alert_cast<lt::listen_succeeded_alert>(a)) {
			// 按 (是否回环, 协议族, socket_type) 精准清除对应通道的监听错误，既不让回环成功抹除公网端口冲突，也不让回环重试后残留旧错
			{
				std::lock_guard<std::mutex> net(m_network_mutex);
				m_network.listen_errors.erase({t->address.is_loopback(), t->address.is_v6(), static_cast<std::uint8_t>(t->socket_type)});
			}
			out.push_back(alert_of(AlertKind::ListenSucceeded, *a, std::string()));
		} else if (lt::alert_cast<lt::socks5_alert>(a)) {
			// 经代理的 UDP（DHT、uTP、UDP 的 tracker）连代理或握手失败：连不上、读写出错时 libtorrent 按退避自己重试，
			// 握手被拒（版本不对、要认证、认证方式不支持）后不再重试
			std::lock_guard<std::mutex> net(m_network_mutex);
			m_network.proxy_error = a->message();
		} else if (auto* t = lt::alert_cast<lt::listen_failed_alert>(a)) {
			// 主机未启用 IPv6 协议栈时忽略 IPv6 的 EAFNOSUPPORT / EADDRNOTAVAIL，其余真实绑定错误按回环、协议族与传输类型独立记录
			bool const no_ipv6_stack = t->address.is_v6()
				&& (t->error == boost::system::errc::address_family_not_supported
					|| t->error == boost::system::errc::address_not_available);
			if (!no_ipv6_stack) {
				std::lock_guard<std::mutex> net(m_network_mutex);
				m_network.listen_errors[{t->address.is_loopback(), t->address.is_v6(), static_cast<std::uint8_t>(t->socket_type)}] = a->message();
			}
			out.push_back(alert_of(AlertKind::ListenFailed, *a, std::string()));
		} else if (auto* t = lt::alert_cast<lt::portmap_alert>(a)) {
			{
				std::lock_guard<std::mutex> net(m_network_mutex);
				auto const port = static_cast<std::uint16_t>(t->external_port);
				bool const is_udp = t->map_protocol == lt::portmap_protocol::udp;
				if (t->map_transport == lt::portmap_transport::upnp) {
					if (is_udp) {
						m_network.upnp_udp_port = port;
						m_network.upnp_udp_mapping = t->mapping;
					} else {
						m_network.upnp_tcp_port = port;
						m_network.upnp_tcp_mapping = t->mapping;
					}
					if (m_network.upnp_tcp_port != 0 && m_network.upnp_udp_port != 0) {
						m_network.upnp_error.clear();
					}
				} else {
					if (is_udp) {
						m_network.natpmp_udp_port = port;
						m_network.natpmp_udp_mapping = t->mapping;
					} else {
						m_network.natpmp_tcp_port = port;
						m_network.natpmp_tcp_mapping = t->mapping;
					}
					if (m_network.natpmp_tcp_port != 0 && m_network.natpmp_udp_port != 0) {
						m_network.natpmp_error.clear();
					}
				}
			}
			out.push_back(alert_of(AlertKind::PortMapped, *a, std::string()));
		} else if (auto* t = lt::alert_cast<lt::portmap_error_alert>(a)) {
			{
				std::lock_guard<std::mutex> net(m_network_mutex);
				// 映射失效（租期到了没续上、路由器重启）也报这个：按 mapping 句柄精确清零对应协议端口；
				// 仅网关级/整体故障（mapping == -1）清零该传输层双协议旧端口，避免单协议首次失败误清另一协议已成功的映射
				if (t->map_transport == lt::portmap_transport::upnp) {
					if (m_network.upnp_tcp_mapping && *m_network.upnp_tcp_mapping == t->mapping) {
						m_network.upnp_tcp_port = 0;
						m_network.upnp_tcp_mapping.reset();
					} else if (m_network.upnp_udp_mapping && *m_network.upnp_udp_mapping == t->mapping) {
						m_network.upnp_udp_port = 0;
						m_network.upnp_udp_mapping.reset();
					} else if (t->mapping == lt::port_mapping_t{-1}) {
						m_network.upnp_tcp_port = 0;
						m_network.upnp_udp_port = 0;
						m_network.upnp_tcp_mapping.reset();
						m_network.upnp_udp_mapping.reset();
					}
					m_network.upnp_error = t->error.message();
				} else {
					if (m_network.natpmp_tcp_mapping && *m_network.natpmp_tcp_mapping == t->mapping) {
						m_network.natpmp_tcp_port = 0;
						m_network.natpmp_tcp_mapping.reset();
					} else if (m_network.natpmp_udp_mapping && *m_network.natpmp_udp_mapping == t->mapping) {
						m_network.natpmp_udp_port = 0;
						m_network.natpmp_udp_mapping.reset();
					} else if (t->mapping == lt::port_mapping_t{-1}) {
						m_network.natpmp_tcp_port = 0;
						m_network.natpmp_udp_port = 0;
						m_network.natpmp_tcp_mapping.reset();
						m_network.natpmp_udp_mapping.reset();
					}
					m_network.natpmp_error = t->error.message();
				}
			}
			out.push_back(alert_of(AlertKind::PortMapFailed, *a, std::string()));
		} else if (auto* t = lt::alert_cast<lt::session_stats_alert>(a)) {
			static int const dht_nodes = lt::find_metric_idx("dht.dht_nodes");
			static int const incoming = lt::find_metric_idx("net.has_incoming_connections");
			auto const counters = t->counters();
			{
				std::lock_guard<std::mutex> net(m_network_mutex);
				m_network.dht_nodes = counters[dht_nodes];
				m_network.incoming = counters[incoming] != 0;
			}
			out.push_back(alert_of(AlertKind::Stats, *a, std::string()));
		}
	}
	return out;
}

rust::Vec<std::uint8_t> create_torrent(rust::Str path, CreateOptions const& options) {
	std::filesystem::path const full = std::filesystem::absolute(string_of(path));
	lt::create_torrent torrent(lt::list_files(full.string()), options.piece_size,
		options.v1_only ? lt::create_torrent::v1_only : lt::create_flags_t{});
	torrent.set_priv(options.private_torrent);
	if (!options.tracker.empty()) torrent.add_tracker(string_of(options.tracker));
	lt::set_piece_hashes(torrent, full.parent_path().string());
	return bytes_out(torrent.generate_buf());
}

bool hide_file(rust::Str path) {
#ifdef _WIN32
	if (path.empty()) return false;
	int const needed = MultiByteToWideChar(CP_UTF8, 0, path.data(), static_cast<int>(path.size()), nullptr, 0);
	if (needed <= 0) return false;
	std::wstring wide(static_cast<std::size_t>(needed), L'\0');
	if (MultiByteToWideChar(CP_UTF8, 0, path.data(), static_cast<int>(path.size()), wide.data(), needed) <= 0) return false;
	// 超过 MAX_PATH 时先经 GetFullPathNameW 规范化（消除 /、.、.. 与重复分隔符），再补充长路径扩展前缀（\\?\ 或 \\?\UNC\）
	if (wide.size() >= MAX_PATH && wide.rfind(L"\\\\?\\", 0) != 0) {
		DWORD const full_len = GetFullPathNameW(wide.c_str(), 0, nullptr, nullptr);
		if (full_len > 0) {
			std::wstring normalized(static_cast<std::size_t>(full_len), L'\0');
			DWORD const written = GetFullPathNameW(wide.c_str(), full_len, normalized.data(), nullptr);
			if (written > 0 && written < full_len) {
				normalized.resize(written);
				wide = std::move(normalized);
			}
		} else {
			std::replace(wide.begin(), wide.end(), L'/', L'\\');
		}
		if (wide.rfind(L"\\\\?\\", 0) != 0) {
			if (wide.rfind(L"\\\\", 0) == 0) {
				wide = L"\\\\?\\UNC\\" + wide.substr(2);
			} else {
				wide = L"\\\\?\\" + wide;
			}
		}
	}
	DWORD const attrs = GetFileAttributesW(wide.c_str());
	if (attrs == INVALID_FILE_ATTRIBUTES) return false;
	if ((attrs & FILE_ATTRIBUTE_HIDDEN) != 0) return true;
	return SetFileAttributesW(wide.c_str(), attrs | FILE_ATTRIBUTE_HIDDEN) != 0;
#else
	(void)path;
	return true;
#endif
}

rust::Vec<std::uint8_t> resume_from_torrent_file(rust::Slice<std::uint8_t const> torrent) {
	return bytes_out(lt::write_resume_data_buf(lt::load_torrent_buffer(bytes_of(torrent))));
}

namespace {

// 续传数据读出的加入参数，须有种子信息
lt::add_torrent_params with_metadata(rust::Slice<std::uint8_t const> resume) {
	lt::add_torrent_params params = lt::read_resume_data(bytes_of(resume));
	if (!params.ti) throw std::invalid_argument("续传数据里没有种子信息");
	return params;
}

} // namespace

Described describe(rust::Slice<std::uint8_t const> resume) {
	lt::add_torrent_params const params = with_metadata(resume);
	lt::file_storage const& layout = params.ti->layout();
	// 没记文件优先级时都要下
	auto const wanted = [&](lt::file_index_t const i) {
		return !layout.pad_file_at(i)
			&& (std::size_t(static_cast<int>(i)) >= params.file_priorities.size()
				|| params.file_priorities[std::size_t(static_cast<int>(i))] != lt::dont_download);
	};
	Described out;
	out.id = rust::String(canonical(params.ti->info_hashes()));
	out.name = text_of(layout.name());
	out.private_torrent = params.ti->priv();
	// 与 libtorrent 的存储起的名字相同（mmap_storage.cpp、pread_storage.cpp：按 info_hashes().get_best()）
	out.part_file = rust::String("." + lt::aux::to_hex(params.ti->info_hashes().get_best()) + ".parts");
	std::vector<std::int64_t> file_done(std::size_t(layout.num_files()), 0);
	out.done = 0;
	for (lt::piece_index_t const piece : layout.piece_range()) {
		if (piece >= params.have_pieces.end_index() || !params.have_pieces[piece]) continue;
		for (lt::file_slice const& slice : layout.map_block(piece, 0, layout.piece_size(piece))) {
			auto const idx = std::size_t(static_cast<int>(slice.file_index));
			if (idx < file_done.size()) file_done[idx] += slice.size;
			if (wanted(slice.file_index)) out.done += slice.size;
		}
	}
	std::optional<lt::piece_index_t> previous_end;
	for (lt::file_index_t const i : layout.file_range()) {
		// 对齐用的填充文件不是内容，不下载、不列出
		if (layout.pad_file_at(i)) continue;
		auto const renamed = params.renamed_files.find(i);
		auto const idx = std::size_t(static_cast<int>(i));
		FileEntry entry;
		entry.index = static_cast<std::int32_t>(i);
		entry.path = text_of(renamed == params.renamed_files.end() ? layout.file_path(i) : renamed->second);
		entry.size = layout.file_size(i);
		entry.done = idx < file_done.size() ? file_done[idx] : 0;
		entry.wanted = wanted(i);
		entry.shares_previous_piece = entry.size > 0 && previous_end == layout.piece_index_at_file(i);
		if (entry.size > 0) previous_end = layout.last_piece_index_at_file(i);
		out.files.push_back(std::move(entry));
	}
	return out;
}

rust::Vec<std::uint8_t> place(rust::Slice<std::uint8_t const> resume, rust::Str root, rust::Slice<std::int32_t const> wanted) {
	lt::add_torrent_params params = with_metadata(resume);
	std::string const name = string_of(root);
	if (name.empty() || name == "." || name == ".." || name.find_first_of("/\\") != std::string::npos)
		throw std::invalid_argument("根名要是一个路径段：" + name);
	lt::file_storage const& layout = params.ti->layout();
	std::string const& original = layout.name();
	params.renamed_files.clear();
	if (name != original) {
		for (lt::file_index_t const i : layout.file_range()) {
			// 填充文件不写到磁盘，种子里没写路径的放在 .pad/ 下、不在种子名之下（torrent_info.cpp），不改
			if (layout.pad_file_at(i)) continue;
			// 单文件的种子路径即种子名，多文件的以种子名的目录开头（分隔符为本平台的）
			std::string const path = layout.file_path(i);
			if (path == original) {
				params.renamed_files[i] = name;
			} else if (path.size() > original.size() && path.compare(0, original.size(), original) == 0
				&& (path[original.size()] == '/' || path[original.size()] == '\\')) {
				params.renamed_files[i] = name + path.substr(original.size());
			} else {
				throw std::logic_error("种子里的文件不在种子名之下：" + path);
			}
		}
	}
	params.file_priorities = build_file_priorities(layout, wanted);
	params.piece_priorities.clear();
	params.flags &= ~(lt::torrent_flags::upload_mode | lt::torrent_flags::paused | lt::torrent_flags::seed_mode
		| lt::torrent_flags::auto_managed);
	return bytes_out(lt::write_resume_data_buf(params));
}

} // namespace solen
