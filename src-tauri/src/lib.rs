use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;

static AUDIT_PID: Mutex<Option<u32>> = Mutex::new(None);
static AUDIT_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Tạo tiến trình con không bật cửa sổ console trên Windows.
fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
}

/// Lệnh yt-dlp kèm sẵn đường dẫn ffmpeg và cookies (nếu có chọn).
/// Deno nằm cùng thư mục với yt-dlp.exe nên yt-dlp tự tìm thấy.
fn ytdlp_command(cookies_browser: Option<&str>) -> Command {
    let mut cmd = hidden_command(get_tool_path("yt-dlp"));
    if let Some(ffdir) = get_ffmpeg_dir() {
        cmd.arg("--ffmpeg-location").arg(ffdir);
    }
    if let Some(browser) = selected_browser(cookies_browser) {
        cmd.arg("--cookies-from-browser").arg(browser);
    }
    cmd
}

fn selected_browser(choice: Option<&str>) -> Option<&str> {
    choice.map(str::trim).filter(|b| !b.is_empty() && *b != "none")
}

/// Tìm đường dẫn file thực thi đi kèm app (yt-dlp hoặc ffmpeg).
/// Ưu tiên: thư mục bin/ cùng cấp exe > cùng cấp exe > fallback tìm trong PATH hệ thống.
fn get_tool_path(name: &str) -> std::path::PathBuf {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            // 1. Tìm trong thư mục bin/ cùng cấp
            let in_bin = exe_dir.join("bin").join(format!("{}.exe", name));
            if in_bin.exists() {
                return in_bin;
            }
            // 2. Tìm ngay tại thư mục app
            let direct = exe_dir.join(format!("{}.exe", name));
            if direct.exists() {
                return direct;
            }
        }
    }
    // 3. Fallback: tìm trong biến môi trường PATH hệ thống
    std::path::PathBuf::from(name)
}

/// Lấy thư mục chứa ffmpeg (để truyền vào --ffmpeg-location cho yt-dlp)
fn get_ffmpeg_dir() -> Option<String> {
    let ffmpeg_path = get_tool_path("ffmpeg");
    if ffmpeg_path.exists() {
        ffmpeg_path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
    } else {
        None
    }
}

#[derive(Serialize, Deserialize)]
pub struct SystemStatus {
    pub ytdlp_installed: bool,
    pub ytdlp_version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProgressPayload {
    pub percent: f32,
    pub speed: String,
    pub eta: String,
    pub total: String,
    pub status: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SubtitleBatchResult {
    pub folder: String,
    pub processed: usize,
    pub downloaded: u32,
    pub skipped: u32,
    pub failed: u32,
}

fn ytdlp_version() -> Option<String> {
    let out = hidden_command(get_tool_path("yt-dlp"))
        .arg("--version")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[tauri::command(async)]
fn check_system() -> SystemStatus {
    let version = ytdlp_version();
    SystemStatus {
        ytdlp_installed: version.is_some(),
        ytdlp_version: version.unwrap_or_default(),
    }
}

#[tauri::command]
async fn update_ytdlp() -> Result<String, String> {
    let output = hidden_command(get_tool_path("yt-dlp"))
        .arg("-U")
        .output()
        .map_err(|e| format!("Không thể chạy yt-dlp: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "Không thể cập nhật yt-dlp đang được app sử dụng: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(format!(
        "yt-dlp hiện tại là phiên bản: {}",
        ytdlp_version().unwrap_or_else(|| "Mới nhất".to_string())
    ))
}

fn is_cookie_extraction_error(raw_err: &str) -> bool {
    let lower = raw_err.to_lowercase();
    lower.contains("could not copy")
        || lower.contains("cookie database")
        || lower.contains("cookies database")
        || (lower.contains("could not find") && lower.contains("cookies"))
        || lower.contains("failed to decrypt with dpapi")
        || lower.contains("dpapi")
}

fn is_bot_challenge_error(raw_err: &str) -> bool {
    // Không dò "confirm you": câu "confirm your age" là giới hạn tuổi, không phải chặn bot.
    let lower = raw_err.to_lowercase();
    lower.contains("not a bot") || lower.contains("captcha challenge")
}

fn is_rate_limit_error(raw_err: &str) -> bool {
    let lower = raw_err.to_lowercase();
    lower.contains("http error 429")
        || lower.contains("too many requests")
        || lower.contains("rate-limited")
        || lower.contains("available, try again later")
}

fn is_geo_error(raw_err: &str) -> bool {
    raw_err
        .to_lowercase()
        .contains("available in your country")
}

/// Lỗi chỉ chặn luồng phát: thông tin video trên trang web thường vẫn đọc được.
fn is_playback_blocked_error(raw_err: &str) -> bool {
    let lower = raw_err.to_lowercase();
    is_bot_challenge_error(raw_err)
        || is_rate_limit_error(raw_err)
        || is_geo_error(raw_err)
        || lower.contains("requested format is not available")
        || lower.contains("no video formats found")
}

fn format_ytdlp_error(raw_err: &str) -> String {
    let lower = raw_err.to_lowercase();

    // Các lỗi chặn phải xét trước: YouTube cũng mở đầu chúng bằng "Video unavailable".
    if is_bot_challenge_error(raw_err) {
        return "YouTube đang nghi ngờ mạng/máy này là bot nên chặn phân tích. Cách xử lý: (1) bấm 'Update yt-dlp' rồi thử lại; (2) đăng nhập YouTube trên Firefox và chọn Cookies: Firefox; (3) tắt VPN/proxy hoặc đổi mạng (ví dụ phát 4G).".to_string();
    }
    if is_rate_limit_error(raw_err) {
        return "YouTube đang tạm giới hạn mạng này do gửi quá nhiều yêu cầu, có thể kéo dài tới 1 giờ. Vui lòng chờ rồi thử lại, hoặc đổi mạng.".to_string();
    }
    if is_geo_error(raw_err) {
        return "Video bị chặn khu vực địa lý: Chủ sở hữu kênh giới hạn không cho phép phát video này tại địa chỉ IP / quốc gia của bạn. Vui lòng bật VPN hoặc đổi vị trí mạng sang quốc gia khác để phân tích.".to_string();
    }
    if lower.contains("confirm your age") {
        return "Video giới hạn độ tuổi. Hãy đăng nhập YouTube trên Firefox rồi chọn Cookies: Firefox và thử lại.".to_string();
    }

    // Video deleted / removed / private / unavailable
    if lower.contains("video unavailable")
        || lower.contains("this video is unavailable")
        || lower.contains("this video has been removed")
        || lower.contains("private video")
    {
        return "Video không khả dụng (Video này không tồn tại, đã bị chủ kênh xóa, bị ẩn hoặc đang đặt ở chế độ Riêng tư trên YouTube).".to_string();
    }

    // Cookie extraction / decryption failure on Windows
    if is_cookie_extraction_error(raw_err) {
        return "Không đọc được Cookie từ trình duyệt đã chọn. Chrome, Edge và Brave trên Windows mã hóa cookie nên thường không đọc được; hãy dùng Firefox hoặc chọn 'Không dùng cookies'.".to_string();
    }

    if lower.contains("requested format is not available") {
        return "YouTube không cung cấp luồng phát cho video này. Hãy kiểm tra video có xem được trong trình duyệt, rồi thử chọn Cookies từ trình duyệt đó và phân tích lại.".to_string();
    }

    // Channel or Playlist not found
    if lower.contains("not found")
        || lower.contains("unable to extract channel")
        || lower.contains("does not exist")
    {
        return "Không tìm thấy dữ liệu. Kênh hoặc Danh sách phát này không tồn tại hoặc đã bị đổi tên/xóa.".to_string();
    }

    // Invalid URL / ID
    if lower.contains("incomplete youtube id") || lower.contains("does not look like a valid") {
        return "Đường dẫn không hợp lệ. Vui lòng kiểm tra lại link YouTube đã nhập.".to_string();
    }

    // Network connection error
    if lower.contains("temporary failure in name resolution")
        || lower.contains("network is unreachable")
        || lower.contains("connection refused")
        || lower.contains("timed out")
        || lower.contains("failed to establish a new connection")
    {
        return "Lỗi kết nối mạng: Không thể kết nối tới máy chủ YouTube. Vui lòng kiểm tra lại Internet.".to_string();
    }

    // Fallback: clean up yt-dlp technical prefixes if any
    let cleaned = raw_err
        .lines()
        .filter(|l| l.contains("ERROR:") || !l.trim().is_empty())
        .map(|l| l.trim_start_matches("ERROR:").trim())
        .collect::<Vec<_>>()
        .join(" ");

    if cleaned.trim().is_empty() {
        "Không thể phân tích dữ liệu từ YouTube. Vui lòng thử lại sau.".to_string()
    } else {
        cleaned
    }
}

/// Client bổ sung khi client mặc định bị chặn; "default" giữ nguyên lựa chọn của yt-dlp.
const FALLBACK_CLIENTS: &str = "youtube:player_client=default,web_embedded,android_vr";

fn build_analyze_command(
    url: &str,
    is_playlist_or_channel: bool,
    cookies_browser: Option<&str>,
    metadata_fallback: bool,
) -> Command {
    let mut cmd = ytdlp_command(cookies_browser);
    cmd.args(["--dump-single-json", "--no-warnings"]);

    if metadata_fallback {
        cmd.args(["--extractor-args", FALLBACK_CLIENTS, "--ignore-no-formats-error"]);
    }

    if is_playlist_or_channel {
        cmd.arg("--flat-playlist");
    } else {
        cmd.args(["--skip-download", "--no-playlist"]);
    }

    cmd.arg("--").arg(url);
    cmd
}

/// Chạy yt-dlp và đọc JSON từ stdout; khi lỗi trả về stderr nguyên bản.
fn run_json(mut cmd: Command) -> Result<serde_json::Value, String> {
    let output = cmd
        .output()
        .map_err(|e| format!("Không thể khởi chạy yt-dlp: {}", e))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Lỗi khi phân giải dữ liệu JSON từ yt-dlp: {}", e))
}

#[tauri::command]
async fn analyze_url(
    url: String,
    cookies_browser: Option<String>,
) -> Result<serde_json::Value, String> {
    let trimmed_url = url.trim();
    if trimmed_url.is_empty() {
        return Err("Vui lòng nhập đường dẫn URL YouTube hợp lệ.".to_string());
    }

    let is_watch_video = trimmed_url.contains("/watch") || trimmed_url.contains("youtu.be/");
    let is_playlist_or_channel = !is_watch_video
        && (trimmed_url.contains("/@")
            || trimmed_url.contains("/channel/")
            || trimmed_url.contains("/c/")
            || trimmed_url.contains("/playlist")
            || trimmed_url.contains("/user/"));

    let mut browser = selected_browser(cookies_browser.as_deref());
    let mut result = run_json(build_analyze_command(
        trimmed_url,
        is_playlist_or_channel,
        browser,
        false,
    ));

    // Không đọc được cookie của trình duyệt -> thử lại không dùng cookie.
    if browser.is_some() && matches!(&result, Err(e) if is_cookie_extraction_error(e)) {
        browser = None;
        result = run_json(build_analyze_command(
            trimmed_url,
            is_playlist_or_channel,
            browser,
            false,
        ));
    }

    // Luồng phát bị chặn -> thử thêm client khác, và chấp nhận kết quả chỉ có metadata.
    if matches!(&result, Err(e) if is_playback_blocked_error(e)) {
        let fallback = run_json(build_analyze_command(
            trimmed_url,
            is_playlist_or_channel,
            browser,
            true,
        ));
        if let Ok(json) = fallback {
            if has_useful_metadata(&json) {
                return Ok(json);
            }
        }
    }

    result.map_err(|e| format_ytdlp_error(&e))
}

/// Khi bị chặn hoàn toàn, yt-dlp chỉ trả về tiêu đề giả "youtube video #ID".
fn has_useful_metadata(json: &serde_json::Value) -> bool {
    !json["channel"].is_null() || !json["view_count"].is_null() || json["entries"].is_array()
}

#[tauri::command]
fn select_save_path(default_filename: String, filter_ext: String) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_file_name(&default_filename);

    if let Some(dl) = dirs::download_dir() {
        dialog = dialog.set_directory(&dl);
    }

    if !filter_ext.is_empty() {
        let ext = filter_ext.trim_start_matches('.').to_lowercase();
        dialog = dialog.add_filter(&format!("Tệp {}", ext.to_uppercase()), &[&ext]);
    }

    let result = dialog.save_file();
    result.map(|mut p| {
        if !filter_ext.is_empty() && p.extension().is_none() {
            let ext = filter_ext.trim_start_matches('.').to_lowercase();
            p.set_extension(ext);
        }
        p.to_string_lossy().to_string()
    })
}

#[tauri::command]
fn select_folder() -> Option<String> {
    let mut dialog = rfd::FileDialog::new();
    if let Some(dl) = dirs::download_dir() {
        dialog = dialog.set_directory(&dl);
    }
    dialog
        .pick_folder()
        .map(|p| p.to_string_lossy().to_string())
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(100)
        .collect();

    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let upper = cleaned.to_uppercase();
    if reserved
        .iter()
        .any(|&r| upper == r || upper.starts_with(&format!("{}.", r)))
    {
        format!("{}_safe", cleaned)
    } else if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

#[derive(serde::Serialize)]
struct ThumbnailBatchResult {
    folder: String,
    downloaded: u32,
    failed: usize,
    total: usize,
}

#[tauri::command]
async fn download_all_thumbnails(
    app: AppHandle,
    folder: String,
    channel_name: String,
    videos: Vec<serde_json::Value>,
) -> Result<ThumbnailBatchResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let safe_channel = sanitize_filename(&channel_name);
        let target_dir = std::path::Path::new(&folder).join(&safe_channel);
        std::fs::create_dir_all(&target_dir).map_err(|e| format!("Lỗi tạo thư mục: {}", e))?;

        let total = videos.len();
        let mut downloaded: u32 = 0;

        for (idx, video) in videos.iter().enumerate() {
            let id = video["id"].as_str().unwrap_or("");
            let title = video["title"].as_str().unwrap_or("video");
            if id.is_empty() {
                continue;
            }

            if id.len() != 11
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            {
                continue;
            }
            let url = format!("https://i.ytimg.com/vi/{}/maxresdefault.jpg", id);
            let safe_title = sanitize_filename(title);
            let filename = format!("{:03} - {} - {}.jpg", idx + 1, safe_title, id);
            let filepath = target_dir.join(&filename);
            let temporary_path = filepath.with_extension("jpg.part");

            // Download using curl (built-in on Windows 10+)
            let mut cmd = hidden_command("curl");
            cmd.args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--connect-timeout",
                "15",
                "--max-time",
                "60",
                "--retry",
                "2",
                "-o",
                &temporary_path.to_string_lossy(),
                &url,
            ]);

            if let Ok(output) = cmd.output() {
                if output.status.success()
                    && std::fs::metadata(&temporary_path)
                        .map(|m| m.len() > 0)
                        .unwrap_or(false)
                    && std::fs::rename(&temporary_path, &filepath).is_ok()
                {
                    downloaded += 1;
                }
            }
            let _ = std::fs::remove_file(&temporary_path);

            // Emit progress to frontend
            let _ = app.emit(
                "thumbnail-progress",
                serde_json::json!({
                    "current": idx + 1,
                    "total": total,
                    "downloaded": downloaded,
                    "filename": filename
                }),
            );
        }

        Ok(ThumbnailBatchResult {
            folder: target_dir.to_string_lossy().to_string(),
            downloaded,
            failed: total - downloaded as usize,
            total,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn is_regular_video_for_subtitles(video: &serde_json::Value) -> bool {
    let id = video["id"].as_str().unwrap_or("");
    if id.is_empty() {
        return false;
    }

    let duration = video["duration"].as_f64().unwrap_or(0.0);
    if duration <= 0.0 {
        return false;
    }

    let title = video["title"].as_str().unwrap_or("").to_lowercase();
    let url = video["url"].as_str().unwrap_or("").to_lowercase();
    let live_status = video["live_status"].as_str().unwrap_or("").to_lowercase();
    let was_live = video["was_live"].as_bool().unwrap_or(false);

    !was_live
        && live_status != "is_live"
        && live_status != "is_upcoming"
        && live_status != "post_live"
        && !url.contains("/live/")
        && !url.contains("/shorts/")
        && !title.contains("#shorts")
        && !title.contains("[live]")
}

#[tauri::command]
async fn download_all_subtitles(
    app: AppHandle,
    folder: String,
    channel_name: String,
    videos: Vec<serde_json::Value>,
    cookies_browser: Option<String>,
) -> Result<SubtitleBatchResult, String> {
    let safe_channel = sanitize_filename(&channel_name);
    let target_dir = std::path::Path::new(&folder).join(format!("{} - SRT", safe_channel));
    let regular_videos: Vec<&serde_json::Value> = videos
        .iter()
        .filter(|video| is_regular_video_for_subtitles(video))
        .collect();
    let total = regular_videos.len();
    if total == 0 {
        return Err("Không có video thường nào để xuất SRT (đã bỏ qua livestream/short).".to_string());
    }
    let skipped = (videos.len() - total) as u32;
    std::fs::create_dir_all(&target_dir).map_err(|e| format!("Lỗi tạo thư mục SRT: {}", e))?;

    let mut downloaded: u32 = 0;
    let mut failed: u32 = 0;

    for (idx, video) in regular_videos.iter().enumerate() {
        let id = video["id"].as_str().unwrap_or("");
        let title = video["title"].as_str().unwrap_or("video");
        let url = video["url"]
            .as_str()
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .map(|u| u.to_string())
            .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={}", id));

        let safe_title = sanitize_filename(title);
        let output_template = target_dir
            .join(format!("{:03} - {} - {}.%(ext)s", idx + 1, safe_title, id))
            .to_string_lossy()
            .to_string();
        let file_prefix = format!("{:03} - {} - {}.", idx + 1, safe_title, id);

        let mut cmd = ytdlp_command(cookies_browser.as_deref());
        cmd.args([
            "--skip-download",
            "--ignore-no-formats-error",
            "--write-sub",
            "--write-auto-sub",
            "--sub-format",
            "srt",
            "--sub-lang",
            "vi,en",
            "--convert-subs",
            "srt",
            "--no-playlist",
            "-o",
            &output_template,
            "--",
            &url,
        ]);

        match cmd.output() {
            Ok(output) => {
                let has_srt = std::fs::read_dir(&target_dir)
                    .map(|entries| {
                        entries.flatten().any(|entry| {
                            let name = entry.file_name().to_string_lossy().to_string();
                            name.starts_with(&file_prefix) && name.to_lowercase().ends_with(".srt")
                        })
                    })
                    .unwrap_or(false);
                if output.status.success() && has_srt {
                    downloaded += 1;
                } else {
                    failed += 1;
                }
            }
            Err(_) => failed += 1,
        }

        let current = idx + 1;
        let _ = app.emit(
            "subtitle-progress",
            serde_json::json!({
                "current": current,
                "total": total,
                "downloaded": downloaded,
                "skipped": skipped,
                "failed": failed,
                "title": title
            }),
        );
    }

    Ok(SubtitleBatchResult {
        folder: target_dir.to_string_lossy().to_string(),
        processed: total,
        downloaded,
        skipped,
        failed,
    })
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChannelAuditOptions {
    pub channel_url: String,
    pub target_folder: Option<String>,
    pub tabs: Vec<String>,
    pub limit: usize,
    pub download_subs: bool,
    pub download_comments: bool,
    pub download_thumbnails: bool,
    pub anti_bot_delay: bool,
    pub cookies_browser: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ChannelAuditResult {
    pub folder: String,
    pub csv_file: String,
    pub channel_json: String,
    pub ai_transcripts_file: String,
    pub total_crawled: usize,
    pub videos_count: usize,
    pub shorts_count: usize,
    pub streams_count: usize,
    pub total_views: u64,
    pub total_likes: u64,
    pub total_comments: u64,
    pub channel_title: String,
    pub channel_subscribers: String,
    pub sample_videos: Vec<AuditRow>,
}

#[derive(Serialize, Clone, Debug)]
pub struct AuditRow {
    pub tab: String,
    pub id: String,
    pub url: String,
    pub upload_date: String,
    pub title: String,
    pub duration_sec: u64,
    pub duration_formatted: String,
    pub view_count: u64,
    pub like_count: u64,
    pub comment_count: u64,
    pub categories: String,
    pub tags: String,
    pub chapter_count: usize,
    pub live_status: String,
    pub age_limit: i64,
    pub availability: String,
    pub has_auto_subs: bool,
    pub thumbnail_file: String,
    pub top_comments: String,
    pub description: String,
}

fn clean_channel_base_url(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if let Some(idx) = s.find('?') {
        s.truncate(idx);
    }
    if let Some(idx) = s.find('#') {
        s.truncate(idx);
    }
    s = s.trim_end_matches('/').to_string();

    if !s.starts_with("http://") && !s.starts_with("https://") {
        if s.starts_with('@') {
            s = format!("https://www.youtube.com/{}", s);
        } else if s.starts_with("channel/") || s.starts_with("c/") || s.starts_with("user/") {
            s = format!("https://www.youtube.com/{}", s);
        } else if s.starts_with("UC") && s.len() >= 24 {
            s = format!("https://www.youtube.com/channel/{}", s);
        } else {
            s = format!("https://www.youtube.com/@{}", s);
        }
    }

    let suffixes = [
        "/videos",
        "/shorts",
        "/streams",
        "/featured",
        "/community",
        "/playlists",
        "/live",
    ];
    for suffix in suffixes {
        if s.ends_with(suffix) {
            s.truncate(s.len() - suffix.len());
            break;
        }
    }
    s
}

fn clean_vtt_to_plain_text(content: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_line = String::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("WEBVTT")
            || line.starts_with("Kind:")
            || line.starts_with("Language:")
            || line.contains("-->")
            || line.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let mut clean = String::new();
        let mut in_tag = false;
        for ch in line.chars() {
            if ch == '<' {
                in_tag = true;
            } else if ch == '>' {
                in_tag = false;
            } else if !in_tag {
                clean.push(ch);
            }
        }
        let clean = clean.trim();
        if !clean.is_empty() && clean != prev_line {
            lines.push(clean.to_string());
            prev_line = clean.to_string();
        }
    }

    lines.join(" ")
}

fn escape_csv_cell(val: &str) -> String {
    let escaped = val
        .replace('"', "\"\"")
        .replace('\r', " ")
        .replace('\n', " ");
    format!("\"{}\"", escaped)
}

fn format_duration_hms(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, mins, s)
    } else {
        format!("{:02}:{:02}", mins, s)
    }
}

fn get_simple_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    secs.to_string()
}

#[tauri::command]
fn cancel_channel_audit() -> Result<(), String> {
    AUDIT_CANCELLED.store(true, Ordering::SeqCst);
    if let Ok(guard) = AUDIT_PID.lock() {
        if let Some(pid) = *guard {
            #[cfg(target_os = "windows")]
            {
                let _ = hidden_command("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .output();
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
            }
        }
    }
    Ok(())
}

#[tauri::command]
async fn start_channel_audit(
    app: AppHandle,
    options: ChannelAuditOptions,
) -> Result<ChannelAuditResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        AUDIT_CANCELLED.store(false, Ordering::SeqCst);

        let raw_url = options.channel_url.trim();
        if raw_url.is_empty() {
            return Err("Vui lòng nhập đường dẫn kênh YouTube hợp lệ.".to_string());
        }

        let base_url = clean_channel_base_url(raw_url);
        let selected_tabs = if options.tabs.is_empty() {
            vec!["videos".to_string()]
        } else {
            options.tabs.clone()
        };

        let _ = app.emit(
            "channel-audit-progress",
            serde_json::json!({
                "phase": "init",
                "percent": 3,
                "message": format!("Đang kết nối tới kênh: {}", base_url)
            }),
        );

        let mut info_cmd = ytdlp_command(options.cookies_browser.as_deref());
        info_cmd.args(["-J", "--flat-playlist", "--playlist-end", "1", "--no-warnings", "--"]);
        info_cmd.arg(format!("{}/videos", base_url));

        let info_output = info_cmd.output().map_err(|e| format!("Không thể chạy yt-dlp lấy thông tin kênh: {}", e))?;
        let info_stdout = String::from_utf8_lossy(&info_output.stdout);
        let channel_info: serde_json::Value = serde_json::from_str(&info_stdout).unwrap_or(serde_json::json!({}));

        let channel_title = channel_info["channel"]
            .as_str()
            .or_else(|| channel_info["uploader"].as_str())
            .or_else(|| channel_info["title"].as_str())
            .unwrap_or("Kenh_YouTube")
            .to_string();

        let channel_subs = if let Some(subs) = channel_info["channel_follower_count"].as_u64() {
            format!("{} subs", subs)
        } else {
            "N/A".to_string()
        };

        let safe_name = sanitize_filename(&channel_title);
        let timestamp = get_simple_timestamp();
        let target_dir = match &options.target_folder {
            Some(f) if !f.trim().is_empty() => std::path::PathBuf::from(f),
            _ => {
                let dl = dirs::download_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
                dl.join("ViewIndex_Audit").join(format!("{}_{}", safe_name, timestamp))
            }
        };

        std::fs::create_dir_all(&target_dir).map_err(|e| format!("Lỗi tạo thư mục đích: {}", e))?;

        let channel_json_path = target_dir.join("channel.json");
        let _ = std::fs::write(&channel_json_path, serde_json::to_string_pretty(&channel_info).unwrap_or_default());

        let _ = app.emit(
            "channel-audit-progress",
            serde_json::json!({
                "phase": "channel_ready",
                "percent": 8,
                "message": format!("Đã nhận diện kênh '{}' ({}). Đang chuẩn bị quét...", channel_title, channel_subs)
            }),
        );

        let tab_count = selected_tabs.len();
        let mut last_error = None;
        for (tab_idx, tab) in selected_tabs.iter().enumerate() {
            if AUDIT_CANCELLED.load(Ordering::SeqCst) {
                return Err("Quá trình quét kênh đã bị người dùng hủy bỏ.".to_string());
            }

            let tab_dir = target_dir.join(tab);
            std::fs::create_dir_all(&tab_dir).map_err(|e| format!("Lỗi tạo thư mục tab {}: {}", tab, e))?;

            let tab_url = format!("{}/{}", base_url, tab);

            let tab_percent_base = 10 + (tab_idx * 75 / tab_count);
            let _ = app.emit(
                "channel-audit-progress",
                serde_json::json!({
                    "phase": "tab_crawling",
                    "tab": tab,
                    "percent": tab_percent_base,
                    "message": format!("Đang cào dữ liệu tab '{}'...", tab)
                }),
            );

            let mut cmd = ytdlp_command(options.cookies_browser.as_deref());
            cmd.args([
                "--skip-download",
                "--write-info-json",
                "--no-overwrites",
                "--no-warnings",
                "--ignore-no-formats-error",
            ]);

            if options.anti_bot_delay {
                cmd.arg("--sleep-interval").arg("1").arg("--max-sleep-interval").arg("3");
            }

            let out_pattern = format!("{}/%(upload_date)s_%(id)s.%(ext)s", tab_dir.to_string_lossy().replace('\\', "/"));
            cmd.arg("-o").arg(&out_pattern);

            if options.limit > 0 {
                cmd.arg("--playlist-end").arg(options.limit.to_string());
            }

            if options.download_thumbnails {
                cmd.arg("--write-thumbnail").arg("--convert-thumbnails").arg("jpg");
            }

            if options.download_subs {
                cmd.arg("--write-auto-subs")
                    .arg("--sub-langs")
                    .arg("vi.*,en.*")
                    .arg("--sub-format")
                    .arg("vtt");
            }

            if options.download_comments {
                cmd.arg("--write-comments")
                    .arg("--extractor-args")
                    .arg("youtube:max_comments=100,100,0,0;comment_sort=top");
            }

            cmd.arg("--").arg(&tab_url);

            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());

            let mut child = cmd.spawn().map_err(|e| format!("Lỗi khởi chạy yt-dlp cho tab {}: {}", tab, e))?;

            if let Ok(mut guard) = AUDIT_PID.lock() {
                *guard = Some(child.id());
            }

            let stderr = child.stderr.take();
            let stderr_reader = std::thread::spawn(move || {
                let mut output = String::new();
                if let Some(stream) = stderr {
                    let _ = BufReader::new(stream).read_to_string(&mut output);
                }
                output
            });

            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line_result in reader.lines() {
                    if AUDIT_CANCELLED.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(line) = line_result {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            let _ = app.emit(
                                "channel-audit-progress",
                                serde_json::json!({
                                    "phase": "tab_crawling",
                                    "tab": tab,
                                    "log": trimmed,
                                    "message": trimmed
                                }),
                            );
                        }
                    }
                }
            }

            let status = child.wait().map_err(|e| format!("Lỗi chờ yt-dlp cho tab {}: {}", tab, e))?;
            let stderr_output = stderr_reader.join().unwrap_or_default();

            if let Ok(mut guard) = AUDIT_PID.lock() {
                *guard = None;
            }
            // yt-dlp báo lỗi cả khi chỉ một video hỏng hoặc kênh không có tab này:
            // giữ phần đã quét được, chỉ thất bại nếu cuối cùng không có video nào.
            if !status.success() {
                last_error = Some(format!("Quét tab {} thất bại: {}", tab, format_ytdlp_error(&stderr_output)));
            }
        }

        if AUDIT_CANCELLED.load(Ordering::SeqCst) {
            return Err("Quá trình quét kênh đã bị người dùng hủy bỏ.".to_string());
        }

        let _ = app.emit(
            "channel-audit-progress",
            serde_json::json!({
                "phase": "processing",
                "percent": 88,
                "message": "Đang tổng hợp dữ liệu, tạo bảng CSV và kịch bản cho AI..."
            }),
        );

        let mut all_rows: Vec<AuditRow> = Vec::new();
        let mut videos_count = 0;
        let mut shorts_count = 0;
        let mut streams_count = 0;
        let mut total_views: u64 = 0;
        let mut total_likes: u64 = 0;
        let mut total_comments: u64 = 0;

        let mut ai_transcripts = String::new();
        ai_transcripts.push_str(&format!("# TỔNG HỢP KỊCH BẢN / PHỤ ĐỀ KÊNH: {}\n", channel_title));
        ai_transcripts.push_str(&format!("# NGÀY QUÉT: {}\n\n", timestamp));

        for tab in &selected_tabs {
            let tab_dir = target_dir.join(tab);
            if let Ok(entries) = std::fs::read_dir(&tab_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let path_str = path.to_string_lossy().to_string();
                    if path_str.ends_with(".info.json") {
                        if let Ok(content) = std::fs::read_to_string(&path) {
                            if let Ok(d) = serde_json::from_str::<serde_json::Value>(&content) {
                                let id = d["id"].as_str().unwrap_or("").to_string();
                                let title = d["title"].as_str().unwrap_or("").to_string();
                                let url = d["webpage_url"]
                                    .as_str()
                                    .map(|u| u.to_string())
                                    .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={}", id));
                                let raw_date = d["upload_date"].as_str().unwrap_or("");
                                let formatted_date = if raw_date.len() == 8 {
                                    format!("{}-{}-{}", &raw_date[0..4], &raw_date[4..6], &raw_date[6..8])
                                } else {
                                    raw_date.to_string()
                                };
                                let duration = d["duration"].as_u64().unwrap_or(0);
                                let views = d["view_count"].as_u64().unwrap_or(0);
                                let likes = d["like_count"].as_u64().unwrap_or(0);
                                let comments_cnt = d["comment_count"].as_u64().unwrap_or(0);

                                total_views += views;
                                total_likes += likes;
                                total_comments += comments_cnt;

                                match tab.as_str() {
                                    "shorts" => shorts_count += 1,
                                    "streams" => streams_count += 1,
                                    _ => videos_count += 1,
                                }

                                let categories = d["categories"].as_array().map(|arr| {
                                    arr.iter().filter_map(|c| c.as_str()).collect::<Vec<_>>().join("; ")
                                }).unwrap_or_default();

                                let tags = d["tags"].as_array().map(|arr| {
                                    arr.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join("; ")
                                }).unwrap_or_default();

                                let chapter_count = d["chapters"].as_array().map(|c| c.len()).unwrap_or(0);
                                let live_status = d["live_status"].as_str().unwrap_or("not_live").to_string();
                                let age_limit = d["age_limit"].as_i64().unwrap_or(0);
                                let availability = d["availability"].as_str().unwrap_or("public").to_string();

                                let base_prefix = path_str.trim_end_matches(".info.json");
                                let thumb_file = format!("{}.jpg", base_prefix);
                                let has_thumb = std::path::Path::new(&thumb_file).exists();

                                let mut has_subs = false;
                                let mut transcript_text = String::new();
                                if let Ok(dir_entries) = std::fs::read_dir(&tab_dir) {
                                    for de in dir_entries.flatten() {
                                        let p = de.path();
                                        let p_name = p.file_name().unwrap_or_default().to_string_lossy();
                                        let stem = p.file_stem().unwrap_or_default().to_string_lossy();
                                        if (p_name.ends_with(".vtt") || p_name.ends_with(".srt")) && stem.contains(&id) {
                                            has_subs = true;
                                            if let Ok(vtt_raw) = std::fs::read_to_string(&p) {
                                                transcript_text = clean_vtt_to_plain_text(&vtt_raw);
                                                break;
                                            }
                                        }
                                    }
                                }

                                if !transcript_text.is_empty() {
                                    ai_transcripts.push_str("==================================================\n");
                                    ai_transcripts.push_str(&format!("VIDEO: {}\nURL: {}\nNGÀY ĐĂNG: {} | LƯỢT XEM: {} | LIKES: {}\n", title, url, formatted_date, views, likes));
                                    ai_transcripts.push_str("==================================================\n");
                                    ai_transcripts.push_str(&transcript_text);
                                    ai_transcripts.push_str("\n\n");
                                }

                                let top_comments_summary = if let Some(comments) = d["comments"].as_array() {
                                    comments.iter().take(5).filter_map(|c| {
                                        c["text"].as_str().map(|t| t.replace('\n', " ").replace('\r', "").trim().to_string())
                                    }).collect::<Vec<_>>().join(" || ")
                                } else {
                                    String::new()
                                };

                                let description = d["description"].as_str().unwrap_or("").replace('\r', " ").replace('\n', " ");

                                all_rows.push(AuditRow {
                                    tab: tab.clone(),
                                    id,
                                    url,
                                    upload_date: formatted_date,
                                    title,
                                    duration_sec: duration,
                                    duration_formatted: format_duration_hms(duration),
                                    view_count: views,
                                    like_count: likes,
                                    comment_count: comments_cnt,
                                    categories,
                                    tags,
                                    chapter_count,
                                    live_status,
                                    age_limit,
                                    availability,
                                    has_auto_subs: has_subs,
                                    thumbnail_file: if has_thumb { thumb_file } else { String::new() },
                                    top_comments: top_comments_summary,
                                    description,
                                });
                            }
                        }
                    }
                }
            }
        }

        if let (true, Some(err)) = (all_rows.is_empty(), last_error) {
            return Err(err);
        }

        all_rows.sort_by_key(|r| std::cmp::Reverse(r.view_count));

        let total_crawled = all_rows.len();

        let csv_path = target_dir.join("videos.csv");
        let mut csv_content = String::from("\u{FEFF}");
        csv_content.push_str("Tab,ID,URL,Ngày đăng,Tiêu đề,Thời lượng (giây),Thời lượng,Lượt xem,Lượt thích,Số bình luận,Danh mục,Tags,Số Chapters,Trạng thái Live,Giới hạn tuổi,Khả dụng,Có Transcript,Tệp Thumbnail,Top Bình luận,Mô tả\n");

        for r in &all_rows {
            let line = format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                escape_csv_cell(&r.tab),
                escape_csv_cell(&r.id),
                escape_csv_cell(&r.url),
                escape_csv_cell(&r.upload_date),
                escape_csv_cell(&r.title),
                r.duration_sec,
                escape_csv_cell(&r.duration_formatted),
                r.view_count,
                r.like_count,
                r.comment_count,
                escape_csv_cell(&r.categories),
                escape_csv_cell(&r.tags),
                r.chapter_count,
                escape_csv_cell(&r.live_status),
                r.age_limit,
                escape_csv_cell(&r.availability),
                if r.has_auto_subs { "Có" } else { "Không" },
                escape_csv_cell(&r.thumbnail_file),
                escape_csv_cell(&r.top_comments),
                escape_csv_cell(&r.description),
            );
            csv_content.push_str(&line);
        }
        let _ = std::fs::write(&csv_path, csv_content);

        let ai_transcripts_path = target_dir.join("transcripts_for_ai.txt");
        let _ = std::fs::write(&ai_transcripts_path, ai_transcripts);

        let summary_json_path = target_dir.join("summary.json");
        let summary_data = serde_json::json!({
            "channel_title": channel_title,
            "channel_subscribers": channel_subs,
            "total_crawled": total_crawled,
            "videos_count": videos_count,
            "shorts_count": shorts_count,
            "streams_count": streams_count,
            "total_views": total_views,
            "total_likes": total_likes,
            "total_comments": total_comments,
            "folder": target_dir.to_string_lossy().to_string(),
            "csv_file": csv_path.to_string_lossy().to_string(),
            "ai_transcripts_file": ai_transcripts_path.to_string_lossy().to_string()
        });
        let _ = std::fs::write(&summary_json_path, serde_json::to_string_pretty(&summary_data).unwrap_or_default());

        let _ = app.emit(
            "channel-audit-progress",
            serde_json::json!({
                "phase": "done",
                "percent": 100,
                "message": format!("Đã hoàn tất quét {} video! Đã tạo videos.csv và transcripts_for_ai.txt", total_crawled),
                "folder": target_dir.to_string_lossy().to_string()
            }),
        );

        let sample_videos: Vec<AuditRow> = all_rows.into_iter().take(50).collect();

        Ok(ChannelAuditResult {
            folder: target_dir.to_string_lossy().to_string(),
            csv_file: csv_path.to_string_lossy().to_string(),
            channel_json: channel_json_path.to_string_lossy().to_string(),
            ai_transcripts_file: ai_transcripts_path.to_string_lossy().to_string(),
            total_crawled,
            videos_count,
            shorts_count,
            streams_count,
            total_views,
            total_likes,
            total_comments,
            channel_title,
            channel_subscribers: channel_subs,
            sample_videos,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn download_media(
    app: AppHandle,
    url: String,
    kind: String,
    output_path: Option<String>,
    cookies_browser: Option<String>,
) -> Result<String, String> {
    let trimmed_url = url.trim();
    if trimmed_url.is_empty() {
        return Err("URL không hợp lệ.".to_string());
    }

    let target_file_path = output_path.unwrap_or_else(|| {
        let dl = dirs::download_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        dl.join("%(title)s.%(ext)s").to_string_lossy().to_string()
    });

    let mut cmd = ytdlp_command(cookies_browser.as_deref());
    cmd.args([
        "--newline",
        "--progress-template",
        "download:PROGRESS:%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s|%(progress._total_bytes_estimate_str)s",
        "--no-warnings",
        "--no-playlist",
        "--extractor-args",
        FALLBACK_CLIENTS,
    ]);

    let mut out_flag_path = target_file_path.clone();

    if kind.starts_with("format_") {
        let format_id = kind.trim_start_matches("format_");
        cmd.arg("-f").arg(format_id);
    } else {
        match kind.as_str() {
            "video_1080p" => {
                cmd.arg("-f")
                   .arg("bestvideo[height<=1080][ext=mp4]+bestaudio[ext=m4a]/best[height<=1080][ext=mp4]/best")
                   .arg("--merge-output-format")
                   .arg("mp4");
            }
            "video_720p" => {
                cmd.arg("-f")
                   .arg("bestvideo[height<=720][ext=mp4]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best")
                   .arg("--merge-output-format")
                   .arg("mp4");
            }
            "video_best" => {
                cmd.arg("-f")
                    .arg("bestvideo[ext=mp4]+bestaudio[ext=m4a]/best[ext=mp4]/best")
                    .arg("--merge-output-format")
                    .arg("mp4");
            }
            "audio_mp3" => {
                cmd.arg("-f")
                    .arg("ba/b")
                    .arg("-x")
                    .arg("--audio-format")
                    .arg("mp3")
                    .arg("--audio-quality")
                    .arg("320K");
            }
            "thumbnail" => {
                cmd.arg("--skip-download")
                    .arg("--ignore-no-formats-error")
                    .arg("--write-thumbnail")
                    .arg("--convert-thumbnails")
                    .arg("png");
                if out_flag_path.to_lowercase().ends_with(".png") {
                    out_flag_path = out_flag_path[..out_flag_path.len() - 4].to_string();
                }
            }
            kind if kind.starts_with("subtitles") => {
                cmd.arg("--skip-download")
                    .arg("--ignore-no-formats-error")
                    .arg("--write-sub")
                    .arg("--write-auto-sub")
                    .arg("--sub-format")
                    .arg("srt")
                    .arg("--convert-subs")
                    .arg("srt");

                let langs = if kind.starts_with("subtitles:") {
                    kind.trim_start_matches("subtitles:").to_string()
                } else {
                    "en,vi".to_string()
                };
                cmd.arg("--sub-lang").arg(&langs);

                if out_flag_path.to_lowercase().ends_with(".srt") {
                    out_flag_path = out_flag_path[..out_flag_path.len() - 4].to_string();
                }
            }
            _ => {
                cmd.arg("-f").arg("best");
            }
        }
    }

    cmd.arg("-o").arg(&out_flag_path);

    cmd.arg("--").arg(trimmed_url);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());


    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("Lỗi khi kích hoạt tiến trình tải về: {}", e)),
    };

    let stdout = child
        .stdout
        .take()
        .ok_or("Không thể đọc tiến trình stdout")?;
    let stderr = child.stderr.take();

    let stderr_handle = std::thread::spawn(move || {
        let mut err_str = String::new();
        if let Some(err_stream) = stderr {
            let mut bytes = Vec::new();
            let _ = BufReader::new(err_stream).read_to_end(&mut bytes);
            err_str = String::from_utf8_lossy(&bytes).to_string();
        }
        err_str
    });

    let emit_progress = |percent: f32, speed: &str, eta: &str, total: &str, status: String| {
        let _ = app.emit(
            "download-progress",
            ProgressPayload {
                percent,
                speed: speed.trim().to_string(),
                eta: eta.trim().to_string(),
                total: total.trim().to_string(),
                status,
            },
        );
    };
    emit_progress(0.0, "--", "--", "--", "Bắt đầu kết nối tải tệp...".to_string());

    let reader = BufReader::new(stdout);
    for line in reader.lines().flatten() {
        let trimmed = line.trim();
        if trimmed.contains("PROGRESS:") {
            let parts: Vec<&str> = trimmed
                .split("PROGRESS:")
                .nth(1)
                .unwrap_or("")
                .split('|')
                .collect();
            if parts.len() >= 4 {
                let pct = parts[0]
                    .replace('%', "")
                    .trim()
                    .parse::<f32>()
                    .unwrap_or(0.0);
                emit_progress(
                    pct,
                    parts[1],
                    parts[2],
                    parts[3],
                    format!("Đang tải về: {:.1}%", pct),
                );
            }
        } else if trimmed.contains("[Merger]") || trimmed.contains("Merging") {
            let status = "Đang ghép video và âm thanh qua ffmpeg...".to_string();
            emit_progress(98.0, "--", "--", "--", status);
        } else if trimmed.contains("[ExtractAudio]") {
            let status = "Đang chuyển đổi sang định dạng MP3 320kbps...".to_string();
            emit_progress(98.0, "--", "--", "--", status);
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("Lỗi khi chờ tiến trình hoàn tất: {}", e))?;
    let err_output = stderr_handle.join().unwrap_or_default();

    let resolved = resolve_actual_file_path(&target_file_path).filter(|_| status.success());
    if let Some(mut final_path) = resolved {
        // If user specifically requested an .srt file and yt-dlp produced an .en.srt / .vi.srt file:
        // Automatically rename it to the exact target_file_path if target_file_path does not exist!
        if target_file_path.to_lowercase().ends_with(".srt")
            && !std::path::Path::new(&target_file_path).exists()
        {
            if std::fs::rename(&final_path, &target_file_path).is_ok() {
                final_path = target_file_path.clone();
            }
        }

        Ok(final_path)
    } else {
        let msg = if is_bot_challenge_error(&err_output) || is_rate_limit_error(&err_output) {
            format_ytdlp_error(&err_output)
        } else if kind.starts_with("subtitles") {
            "Không thể tìm thấy hoặc tải phụ đề cho video này (YouTube không có phụ đề khả dụng)."
                .to_string()
        } else if err_output.trim().is_empty() {
            "yt-dlp không thể tạo tệp tải về.".to_string()
        } else {
            format_ytdlp_error(&err_output)
        };
        Err(msg)
    }
}

fn resolve_actual_file_path(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    if p.exists() {
        return Some(path.to_string());
    }
    if let Some(parent) = p.parent() {
        if let Some(file_stem) = p.file_stem().and_then(|s| s.to_str()) {
            if let Ok(entries) = std::fs::read_dir(parent) {
                let mut candidates = Vec::new();
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with(file_stem)
                        && !name.ends_with(".part")
                        && !name.ends_with(".ytdl")
                        && !name.ends_with(".temp")
                    {
                        candidates.push(entry.path().to_string_lossy().to_string());
                    }
                }
                // Prefer candidate matching target extension
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let dot_ext = format!(".{}", ext.to_lowercase());
                    if let Some(matched) = candidates
                        .iter()
                        .find(|c| c.to_lowercase().ends_with(&dot_ext))
                    {
                        return Some(matched.clone());
                    }
                }
                if let Some(first) = candidates.into_iter().next() {
                    return Some(first);
                }
            }
        }
    }
    None
}

#[tauri::command]
fn read_text_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| format!("Không thể đọc tệp: {}", e))
}

#[tauri::command]
fn open_file(path: String) -> Result<(), String> {
    if let Some(target) = resolve_actual_file_path(&path) {
        let mut cmd = hidden_command("explorer");
        cmd.arg(&target);

        cmd.spawn()
            .map_err(|e| format!("Không thể mở tệp: {}", e))?;
        Ok(())
    } else {
        Err("Tệp không tồn tại hoặc đã bị di chuyển.".to_string())
    }
}

#[tauri::command]
fn open_file_folder(path: String) -> Result<(), String> {
    let resolved = resolve_actual_file_path(&path).unwrap_or(path);
    let p = std::path::Path::new(&resolved);
    let win_path = resolved.replace('/', "\\");

    let mut cmd = hidden_command("explorer");
    #[cfg(target_os = "windows")]
    {
        if p.exists() && p.is_file() {
            cmd.raw_arg(format!("/select,\"{}\"", win_path));
        } else {
            let parent_dir = if p.is_dir() {
                p.to_path_buf()
            } else {
                p.parent().unwrap_or(p).to_path_buf()
            };
            let win_dir = parent_dir.to_string_lossy().to_string().replace('/', "\\");
            cmd.raw_arg(format!("\"{}\"", win_dir));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let parent = p.parent().unwrap_or(p);
        cmd.arg(parent);
    }

    cmd.spawn()
        .map_err(|e| format!("Không thể mở thư mục: {}", e))?;
    Ok(())
}

#[tauri::command]
fn open_in_browser(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
        return Err("Chỉ cho phép mở các liên kết web http:// hoặc https:// hợp lệ.".to_string());
    }
    let mut cmd = hidden_command("explorer");
    cmd.arg(trimmed);

    cmd.spawn()
        .map_err(|e| format!("Không thể mở trình duyệt: {}", e))?;
    Ok(())
}

#[tauri::command]
async fn check_app_update(app: AppHandle) -> Result<Option<String>, String> {
    if let Ok(updater) = app.updater() {
        match updater.check().await {
            Ok(Some(update)) => Ok(Some(update.version)),
            Ok(None) => Ok(None),
            Err(e) => Err(format!("Lỗi kiểm tra cập nhật: {}", e)),
        }
    } else {
        Ok(None)
    }
}

#[tauri::command]
async fn apply_app_update(app: AppHandle) -> Result<(), String> {
    if let Ok(updater) = app.updater() {
        if let Ok(Some(update)) = updater.check().await {
            update
                .download_and_install(|_downloaded, _total| {}, || {})
                .await
                .map_err(|e| format!("Lỗi tải cài đặt bản cập nhật: {}", e))?;
            app.restart();
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            for (_label, w) in app.webview_windows() {
                let _ = w.show();
                let _ = w.set_focus();
                let _ = w.unminimize();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            check_system,
            update_ytdlp,
            analyze_url,
            select_save_path,
            select_folder,
            download_media,
            download_all_thumbnails,
            download_all_subtitles,
            start_channel_audit,
            cancel_channel_audit,
            read_text_file,
            open_file,
            open_file_folder,
            open_in_browser,
            check_app_update,
            apply_app_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_video_is_not_filtered_as_live() {
        let video = serde_json::json!({
            "id": "4_kbT3_ofgY",
            "duration": 120,
            "live_status": "not_live",
            "url": "https://www.youtube.com/watch?v=4_kbT3_ofgY"
        });
        assert!(is_regular_video_for_subtitles(&video));
        assert!(!is_regular_video_for_subtitles(&serde_json::json!({
            "id": "4_kbT3_ofgY", "duration": 120, "live_status": "is_live"
        })));
    }

    #[test]
    fn only_fallback_overrides_clients() {
        let args = |fallback| {
            build_analyze_command("https://youtu.be/4_kbT3_ofgY", false, None, fallback)
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect::<Vec<_>>()
        };
        assert!(!args(false).contains(&"--extractor-args".to_string()));
        assert!(args(true).contains(&"--ignore-no-formats-error".to_string()));
    }

    #[test]
    fn blocked_errors_are_not_reported_as_deleted_video() {
        let bot = "ERROR: [youtube] x: Sign in to confirm you’re not a bot. Use --cookies";
        let limited = "ERROR: [youtube] x: Video unavailable. This content isn’t available, try again later.";
        let deleted = "ERROR: [youtube] x: Video unavailable. This video has been removed";
        let age = "ERROR: [youtube] x: Sign in to confirm your age.";
        assert!(is_playback_blocked_error(bot) && is_playback_blocked_error(limited));
        assert!(!is_playback_blocked_error(deleted) && !is_playback_blocked_error(age));
        assert!(format_ytdlp_error(limited).contains("tạm giới hạn"));
        assert!(format_ytdlp_error(deleted).contains("không khả dụng"));
        assert!(format_ytdlp_error(age).contains("độ tuổi"));
    }

    #[test]
    fn placeholder_metadata_is_rejected() {
        let blocked = serde_json::json!({"title": "youtube video #x", "channel": null, "view_count": null});
        assert!(!has_useful_metadata(&blocked));
        assert!(has_useful_metadata(&serde_json::json!({"channel": "A"})));
    }
}
