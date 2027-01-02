use crate::icons;
use crate::image_canvas::{self, CanvasEvent, CanvasMode};
use crate::theme;
use hustfy_lib::downloader;
use hustfy_lib::events::CoreEvent;
use hustfy_lib::i18n::Lang;
use hustfy_lib::image_tools::ai_ocr::{self, RembgModel, UpscaleMode};
use hustfy_lib::image_tools::edit::{
    self, BeautifyBg, DateStampStyle, RedactBox, RedactKind, WatermarkMode, WatermarkPos,
};
use hustfy_lib::image_tools::geometry::{self, CombineLayout, ResizeMode};
use hustfy_lib::image_tools::optimize;
use hustfy_lib::image_tools::pdf_gif::{self, PdfPageMode};
use hustfy_lib::image_tools::utilities::{
    self, Base64Format, CompareReport, QrEcLevel, SampledColor,
};
use hustfy_lib::image_tools::{
    self, all_tools, make_preview, tool_meta, PreviewBitmap, ToolCategory, ToolId,
};
use hustfy_lib::state::AppCore;
use iced::widget::image as iced_image;
use iced::widget::{
    button, checkbox, column, container, mouse_area, pick_list, progress_bar, row, scrollable,
    slider, space, text, text_editor, text_input, tooltip, Column,
};
use iced::{clipboard, Alignment, Element, Length, Padding, Task};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

static ACTIVE_IMAGE_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub fn active_image_worker_count() -> usize {
    ACTIVE_IMAGE_WORKERS.load(Ordering::Acquire)
}

struct ImageWorkerGuard;
impl ImageWorkerGuard {
    fn new() -> Self {
        ACTIVE_IMAGE_WORKERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ImageWorkerGuard {
    fn drop(&mut self) {
        ACTIVE_IMAGE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let f = b as f64;
    if f >= MB {
        format!("{:.2} MB", f / MB)
    } else if f >= KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{} B", b)
    }
}

fn tip<'a>(
    target: impl Into<Element<'a, ImageMessage>>,
    label: impl Into<String>,
    p: theme::Palette,
) -> Element<'a, ImageMessage> {
    tooltip(target, text(label.into()).size(11.5).color(p.text), tooltip::Position::Top)
        .gap(6.0)
        .padding(6.0)
        .delay(Duration::from_millis(220))
        .style(theme::card_style(p))
        .into()
}

fn parse_u32(s: &str) -> Option<u32> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        t.parse::<u32>().ok()
    }
}

fn parse_checked_u32(s: &str, label: &str, min: u32, max: u32) -> Result<Option<u32>, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v = t
        .parse::<u32>()
        .map_err(|_| format!("{} must be a whole number ({}–{}).", label, min, max))?;
    if v < min || v > max {
        return Err(format!("{} must be between {} and {}.", label, min, max));
    }
    Ok(Some(v))
}

fn parse_checked_f32(s: &str, label: &str, min: f32, max: f32) -> Result<Option<f32>, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v = t
        .parse::<f32>()
        .map_err(|_| format!("{} must be a valid number ({}–{}).", label, min, max))?;
    if !v.is_finite() || v < min || v > max {
        return Err(format!("{} must be between {} and {}.", label, min, max));
    }
    Ok(Some(v))
}

fn parse_opt_bg_rgb(s: &str) -> Option<[u8; 3]> {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("transparent") || t.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(image_tools::parse_hex_color(t, [255, 255, 255]))
    }
}

fn oriented_dimensions_fast(path: &Path) -> Option<(u32, u32)> {
    let (w, h) = image::image_dimensions(path).ok()?;
    let mut swap = false;
    if let Ok(file) = std::fs::File::open(path) {
        let mut reader = std::io::BufReader::new(file);
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut reader) {
            if let Some(f) = exif_data.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
                if let Some(v) = f.value.get_uint(0) {
                    swap = matches!(v, 5..=8);
                }
            }
        }
    }
    Some(if swap { (h, w) } else { (w, h) })
}

fn format_dims_diff(src: Option<&Path>, dst: &Path) -> String {
    let in_dims = src.and_then(oriented_dimensions_fast);
    let out_dims = oriented_dimensions_fast(dst);
    let in_bytes = src.and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
    let out_bytes = std::fs::metadata(dst).ok().map(|m| m.len());
    let mut parts = Vec::new();
    match (in_dims, out_dims) {
        (Some((iw, ih)), Some((ow, oh))) if (iw, ih) != (ow, oh) => {
            parts.push(format!("{}×{} → {}×{}", iw, ih, ow, oh));
        }
        (_, Some((ow, oh))) => parts.push(format!("{}×{} px", ow, oh)),
        _ => {}
    }
    match (in_bytes, out_bytes) {
        (Some(ib), Some(ob)) if ib > 0 => {
            let pct = (ob as f64 - ib as f64) / ib as f64 * 100.0;
            if pct.abs() >= 1.0 {
                parts.push(format!("{} → {} ({:+.0}%)", fmt_bytes(ib), fmt_bytes(ob), pct));
            } else {
                parts.push(format!("{} → {}", fmt_bytes(ib), fmt_bytes(ob)));
            }
        }
        (_, Some(ob)) => parts.push(fmt_bytes(ob)),
        _ => {}
    }
    parts.join(" · ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoomMode {
    Fit,
    Actual100,
    Zoom200,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocChoice {
    key: String,
    label: String,
}

impl std::fmt::Display for LocChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

fn tr_opt(lang: Lang, s: &str) -> String {
    if lang == Lang::En {
        return s.to_string();
    }
    match s {
        "original" => "Gốc",
        "Quality %" => "Theo chất lượng %",
        "Target KB" => "Theo dung lượng KB",
        "Fit" => "Vừa khung (Fit)",
        "Fill (Crop)" => "Lấp đầy (Crop giữa)",
        "Stretch" => "Kéo giãn (Stretch)",
        "Free" => "Tự do",
        "Horizontal" => "Ghép ngang",
        "Vertical" => "Ghép dọc",
        "Grid" => "Lưới",
        "Text" => "Văn bản",
        "Logo" => "Logo",
        "Date Stamp" => "Đóng dấu ngày",
        "90s Film" => "Phim 90s",
        "Clean Minimal" => "Tối giản",
        "Top Left" => "Trên trái",
        "Top Center" => "Trên giữa",
        "Top Right" => "Trên phải",
        "Center Left" | "Middle Left" => "Giữa trái",
        "Center" => "Giữa",
        "Center Right" | "Middle Right" => "Giữa phải",
        "Bottom Left" => "Dưới trái",
        "Bottom Center" => "Dưới giữa",
        "Bottom Right" => "Dưới phải",
        "Tiled" | "Tiled Grid" => "Lặp phủ kín",
        "None" => "Không",
        "Mono B&W" => "Đen trắng",
        "Sepia" => "Nâu cổ điển",
        "Cyan / Navy" => "Xanh dương / Đêm",
        "Sunset" => "Hoàng hôn",
        "Emerald" => "Ngọc lục bảo",
        "Midnight" => "Nửa đêm",
        "Slate" => "Xám xanh",
        "Ocean" => "Đại dương",
        "Light" => "Sáng",
        "Dark" => "Tối",
        "Auto (System)" => "Tự động (Hệ thống)",
        "Blur" => "Làm mờ",
        "Pixelate" => "Che pixel",
        "Black Box" => "Tô đen",
        "Fit to image" => "Vừa theo ảnh",
        "Images to PDF" => "Gộp ảnh thành PDF",
        "Render Pages" => "Xuất từng trang PDF",
        "Extract Embedded" => "Tách ảnh nhúng",
        "Create GIF" => "Tạo GIF",
        "Extract Frames" => "Tách khung hình",
        "Encode" => "Mã hóa (Ảnh → Base64)",
        "Decode" => "Giải mã (Base64 → Ảnh)",
        "Data URL" => "Data URL",
        "Raw Base64" => "Base64 thuần",
        "HTML <img>" => "Thẻ HTML <img>",
        "CSS background" | "CSS background-image" => "CSS background-image",
        "Split" => "So sánh trượt",
        "Overlay" => "Chồng mờ",
        "Heatmap" => "Bản đồ khác biệt",
        "Fast (Silueta 320px)" => "Nhanh (Silueta 320px)",
        "HQ (ISNet 1024px)" => "Chất lượng cao (ISNet 1024px)",
        "Photo" => "Ảnh chụp",
        "Restore Blurry" => "Phục hồi ảnh mờ",
        "Anime / Art" => "Anime / Tranh vẽ",
        "Fast 2x" => "Nhanh 2x",
        "L (7%)" => "L (7%)",
        "M (15%)" => "M (15%)",
        "Q (25%)" => "Q (25%)",
        "H (30%)" => "H (30%)",
        other => return other.to_string(),
    }
    .to_string()
}

fn loc_choices(lang: Lang, keys: &[String]) -> Vec<LocChoice> {
    keys.iter()
        .map(|k| LocChoice {
            key: k.clone(),
            label: tr_opt(lang, k),
        })
        .collect()
}

fn loc_selected(lang: Lang, key: &str) -> Option<LocChoice> {
    Some(LocChoice {
        key: key.to_string(),
        label: tr_opt(lang, key),
    })
}

fn is_live_diff_tool(id: ToolId) -> bool {
    matches!(
        id,
        ToolId::RotateStraighten
            | ToolId::TextWatermark
            | ToolId::ContrastDuotone
            | ToolId::BlurRedact
            | ToolId::ScreenshotBeautifier
    )
}

fn is_raster_result_tool(id: ToolId) -> bool {
    matches!(
        id,
        ToolId::Compress
            | ToolId::Resize
            | ToolId::Crop
            | ToolId::RotateStraighten
            | ToolId::TextWatermark
            | ToolId::ContrastDuotone
            | ToolId::BlurRedact
            | ToolId::ScreenshotBeautifier
            | ToolId::RemoveBg
            | ToolId::Upscale
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLangChoice {
    tag: String,
    display: String,
}

impl std::fmt::Display for OcrLangChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display)
    }
}

#[derive(Debug, Clone)]
pub struct ToolResultSummary {
    pub title: String,
    pub detail: String,
    pub path: String,
    pub is_raster: bool,
}

pub type PaletteSwatches = Vec<([u8; 3], f32)>;
pub type ColorFullLoad = (Arc<image::DynamicImage>, SampledColor, PaletteSwatches);
pub type ColorSampleLoad = (SampledColor, PaletteSwatches);
type CompressSourceCache = Arc<std::sync::Mutex<Option<(PathBuf, u64, Arc<image::DynamicImage>)>>>;

#[derive(Debug, Clone)]
pub enum ImageMessage {
    // Hub navigation
    SearchChanged(String),
    CategorySelected(ToolCategory),
    OpenTool(ToolId),
    BackToHub,
    ClearStagedFiles,
    SelectPreviewFile(usize),
    ChainResultToTool { path: String, tool: ToolId },

    // Files & Clipboard
    PickFiles,
    PickFirstCompareFile,
    PickSecondFile,
    PickLogoFile,
    PickQrLogoFile,
    ClearQrLogo,
    PasteImage,
    ImagePasted(Result<PathBuf, String>),
    FilesPicked(Vec<PathBuf>),
    FirstComparePicked(Option<PathBuf>),
    SecondFilePicked(Option<PathBuf>),
    LogoFilePicked(Option<PathBuf>),
    QrLogoPicked(Option<PathBuf>),
    MoveFileUp(usize),
    MoveFileDown(usize),
    RemoveFile(usize),
    ClearFiles,
    UseResultAsInput(String),
    CopyImageFile(String),
    CopyImageDone(Result<(), String>),

    // Preview, Zoom & Canvas
    SourceLoaded {
        seq: u64,
        path: PathBuf,
        res: Result<(Arc<image::DynamicImage>, u32, u32), String>,
    },
    PreviewLoaded {
        seq: u64,
        res: Result<PreviewBitmap, String>,
    },
    SecondPreviewLoaded {
        seq: u64,
        res: Result<PreviewBitmap, String>,
    },
    PdfPreviewLoaded {
        seq: u64,
        res: Result<(usize, PreviewBitmap), String>,
    },
    QrPreviewLoaded {
        seq: u64,
        res: Result<PreviewBitmap, String>,
    },
    ResultPreviewLoaded {
        session: u64,
        res: Result<PreviewBitmap, String>,
    },
    CompareDiffLoaded {
        session: u64,
        res: Result<CompareReport, String>,
    },
    SetZoomFit,
    SetZoom100,
    SetZoom200,
    PeekOriginalStart,
    PeekOriginalEnd,
    ResultViewModeChanged(String),
    ExitPostResultEdit,
    Canvas(CanvasEvent),

    // Optimize controls
    CompressModeChanged(String),
    QualityChanged(u8),
    FormatChanged(String),
    CompressEstimateReady {
        seq: u64,
        res: Option<(u64, u64)>,
    },
    TargetKbChanged(String),
    KbFormatChanged(String),
    GifColorsChanged(String),
    GifScaleChanged(u8),
    ExifLoaded {
        session: u64,
        res: Result<Vec<(String, String)>, String>,
    },
    CopyText(String),

    // Geometry controls
    ResizeWChanged(String),
    ResizeHChanged(String),
    ResizePctChanged(String),
    ResizePreset(&'static str),
    ResizeModeChanged(String),
    ResizeNoUpscaleToggled(bool),
    CropAspectChanged(String),
    CropCircleToggled(bool),
    CropInputChanged { field: char, value: String },
    ResetCrop,
    RotateDegSet(i32),
    FlipHToggled(bool),
    FlipVToggled(bool),
    StraightenAngleChanged(f32),
    StraightenAutoCropToggled(bool),
    StraightenBgChanged(String),
    CombineModeChanged(String),
    CombineColsChanged(String),
    CombineSpacingChanged(String),
    CombineMatchSizeToggled(bool),
    CombineBgChanged(String),

    // Edit controls
    WatermarkKindChanged(String),
    WatermarkTextChanged(String),
    WatermarkOpacityChanged(f32),
    WatermarkScaleChanged(f32),
    WatermarkAngleChanged(f32),
    WatermarkPosChanged(String),
    WatermarkColorChanged(String),
    AddTextBackdropToggled(bool),
    DateCustomChanged(String),
    DateStyleChanged(String),
    BrightnessChanged(f32),
    ContrastChanged(f32),
    SaturationChanged(f32),
    ExposureChanged(f32),
    WarmthChanged(f32),
    SharpenChanged(f32),
    InvertToggled(bool),
    DuotoneChanged(String),
    ResetTone,
    RedactKindChanged(String),
    RedactStrengthChanged(u32),
    UndoRedact,
    ClearRedact,
    BeautifyPadChanged(u32),
    BeautifyRadiusChanged(u32),
    BeautifyShadowToggled(bool),
    BeautifyDotsToggled(bool),
    BeautifyBgChanged(String),

    // PDF & GIF controls
    PdfPageModeChanged(String),
    PdfMarginChanged(String),
    PdfToolModeChanged(String),
    PdfPagesSpecChanged(String),
    PdfDpiChanged(String),
    PdfZipToggled(bool),
    GifStudioModeChanged(String),
    GifFpsChanged(u8),
    GifMaxWidthChanged(String),

    // Utilities controls
    QrTextChanged(String),
    QrFgChanged(String),
    QrBgChanged(String),
    QrSizeChanged(String),
    QrEcChanged(String),
    Base64ModeChanged(String),
    Base64FormatChanged(String),
    Base64InputChanged(String),
    PasteBase64,
    Base64Pasted(Option<String>),
    CompareViewChanged(String),
    CompareOpacityChanged(f32),
    ExportCompare { side_by_side: bool },
    ColorSampled {
        session: u64,
        res: Result<ColorSampleLoad, String>,
    },
    ColorFullLoaded {
        session: u64,
        path: PathBuf,
        res: Result<ColorFullLoad, String>,
    },
    WmLogoLoaded {
        path: PathBuf,
        res: Result<Arc<image::DynamicImage>, String>,
    },

    // AI & OCR controls
    OcrLangChanged(OcrLangChoice),
    OcrLangsLoaded(Vec<(String, String)>),
    OcrEditorAction(text_editor::Action),
    OpenWindowsLangSettings,
    AiStatusChecked {
        rembg: bool,
        rembg_hq: bool,
        upscale: bool,
    },
    InstallAiModel(String),
    UninstallAiModel(String),
    AiModelsUninstalled(Result<String, String>),
    AiModelInstalled(Result<String, String>),
    CancelAiInstall,
    RemoveBgModelChanged(String),
    RemoveBgSolidToggled(bool),
    RemoveBgHexChanged(String),
    UpscaleScaleChanged(String),
    UpscaleModeChanged(String),

    // Execute & Results
    Run,
    CancelWork,
    ToggleCombinePreview,
    TaskDone {
        session: u64,
        res: Result<(Vec<ToolResultSummary>, Vec<String>), String>,
    },
    OcrOutputReady {
        session: u64,
        res: Result<(String, String), String>,
    },
    TextOutputReady {
        session: u64,
        res: Result<String, String>,
    },
    SaveOcrTxt,
    OpenFile(String),
    OpenPath(String),
    DismissError,
    ClearCopyFlash(u64),
    ClearNotice(u64),
}

pub struct ImageWorkspace {
    core: Arc<AppCore>,
    search: String,
    category: ToolCategory,
    active_tool: Option<ToolId>,

    files: Vec<PathBuf>,
    staged_files: Vec<PathBuf>,
    active_preview_idx: usize,
    pasted_temps: Vec<PathBuf>,
    retired_pasted_temps: Vec<PathBuf>,
    second_file: Option<PathBuf>,
    logo_file: Option<PathBuf>,
    qr_logo_file: Option<PathBuf>,

    preview_seq: u64,
    tool_session_seq: u64,
    preview_in_flight: bool,
    preview_dirty: bool,
    cached_working: Option<(PathBuf, Arc<image::DynamicImage>, u32, u32)>,
    color_full_rgba: Option<(PathBuf, Arc<image::DynamicImage>)>,
    cached_wm_logo: Option<(PathBuf, Arc<image::DynamicImage>)>,
    orig_preview_handle: Option<iced_image::Handle>,
    orig_preview_size: (u32, u32),
    peek_original: bool,
    preview_handle: Option<iced_image::Handle>,
    preview_size: (u32, u32),
    orig_size: (u32, u32),
    pdf_page_count: Option<usize>,

    // Result preview (kept separate from orig preview for Before/After split!)
    result_preview_handle: Option<iced_image::Handle>,
    result_split_handle: Option<iced_image::Handle>,
    result_preview_size: (u32, u32),
    result_orig_size: (u32, u32),
    result_view_mode: String,
    result_split: f32,
    live_compare: bool,

    // Zoom & pan
    zoom_mode: ZoomMode,
    zoom_custom: Option<f32>,
    pan: [f32; 2],

    // Second image for Compare (no unused second_handle!)
    second_preview_seq: u64,
    second_orig_size: (u32, u32),

    busy: bool,
    job_cancel: Option<Arc<AtomicBool>>,
    batch_progress: Option<(usize, usize, String)>,
    error: Option<String>,
    notice: Option<String>,
    notice_seq: u64,
    results: Vec<ToolResultSummary>,
    missing_paths: std::collections::HashSet<String>,
    text_output: String,
    copied_seq: u64,
    copied_flash: bool,
    copied_tag: Option<String>,

    // Optimize
    compress_mode: String,
    opt_quality: u8,
    opt_format: String,
    opt_target_kb: String,
    kb_format: String,
    gif_colors: String,
    gif_scale: u8,
    exif_rows: Vec<(String, String)>,
    compress_est_seq: u64,
    compress_est_latest: Arc<AtomicU64>,
    compress_est: Option<(u64, u64)>,
    compress_est_loading: bool,
    compress_source_cache: CompressSourceCache,

    // Geometry
    resize_w: String,
    resize_h: String,
    resize_pct: String,
    resize_mode: String,
    resize_no_upscale: bool,
    crop_rect: [f32; 4],
    crop_aspect: String,
    crop_circle: bool,
    crop_x_str: String,
    crop_y_str: String,
    crop_w_str: String,
    crop_h_str: String,
    rotate_deg: i32,
    flip_h: bool,
    flip_v: bool,
    straighten_angle: f32,
    straighten_auto_crop: bool,
    straighten_bg: String,
    combine_mode: String,
    combine_cols: String,
    combine_spacing: String,
    combine_match_size: bool,
    combine_bg: String,
    combine_show_preview: bool,

    // Edit
    wm_kind: String,
    wm_text: String,
    wm_opacity: f32,
    wm_scale: f32,
    wm_angle: f32,
    wm_pos: String,
    wm_custom_pos: Option<(f32, f32)>,
    wm_color: String,
    wm_backdrop: bool,
    date_custom: String,
    date_style: String,
    tone_brightness: f32,
    tone_contrast: f32,
    tone_saturation: f32,
    tone_exposure: f32,
    tone_warmth: f32,
    tone_sharpen: f32,
    tone_invert: bool,
    tone_duotone: String,
    redact_boxes: Vec<RedactBox>,
    redact_kind: String,
    redact_strength: u32,
    beautify_pad: u32,
    beautify_radius: u32,
    beautify_shadow: bool,
    beautify_dots: bool,
    beautify_bg: String,

    // PDF & GIF
    pdf_page_mode: String,
    pdf_margin: String,
    pdf_tool_mode: String,
    pdf_pages_spec: String,
    pdf_dpi: String,
    pdf_zip: bool,
    gif_studio_mode: String,
    gif_fps: u8,
    gif_max_w: String,

    // Utilities
    qr_text: String,
    qr_fg: String,
    qr_bg: String,
    qr_size: String,
    qr_ec: String,
    b64_mode: String,
    b64_fmt: String,
    b64_input: String,
    picked_point: Option<[f32; 2]>,
    picked_color: Option<SampledColor>,
    hover_point: Option<[f32; 2]>,
    hover_color: Option<SampledColor>,
    palette: Vec<([u8; 3], f32)>,
    compare_view: String,
    compare_split: f32,
    compare_opacity: f32,
    compare_a_working: Option<Arc<image::DynamicImage>>,
    compare_b_working: Option<Arc<image::DynamicImage>>,
    compare_b_overlay_handle: Option<iced_image::Handle>,
    compare_diff: Option<(iced_image::Handle, u32, u32)>,
    compare_similarity: Option<f32>,
    compare_psnr: Option<f32>,
    compare_ssim: Option<f32>,

    #[cfg(debug_assertions)]
    qa_pending: Option<(String, bool)>,
    // AI & OCR
    ocr_langs: Vec<OcrLangChoice>,
    ocr_lang: OcrLangChoice,
    ocr_actual_lang: String,
    ocr_content: text_editor::Content,
    rembg_ready: bool,
    rembg_hq_ready: bool,
    upscale_ready: bool,
    ai_installing: Option<String>,
    ai_uninstalling: bool,
    ai_install_progress: f32,
    ai_install_stage: String,
    rembg_model: String,
    rembg_solid: bool,
    rembg_hex: String,
    upscale_scale: String,
    upscale_mode: String,
}

fn duotone_stops(name: &str) -> Option<([u8; 3], [u8; 3])> {
    match name {
        "Mono B&W" => Some(([15, 15, 18], [244, 244, 248])),
        "Sepia" => Some(([42, 26, 16], [240, 222, 185])),
        "Cyan / Navy" => Some(([12, 24, 56], [56, 224, 240])),
        "Sunset" => Some(([48, 12, 64], [255, 146, 72])),
        "Emerald" => Some(([8, 36, 32], [110, 240, 182])),
        _ => None,
    }
}

fn parse_pos(label: &str) -> WatermarkPos {
    WatermarkPos::ALL
        .iter()
        .copied()
        .find(|p| p.label() == label)
        .unwrap_or(WatermarkPos::BottomRight)
}

fn parse_beautify_bg(label: &str) -> BeautifyBg {
    BeautifyBg::ALL
        .iter()
        .copied()
        .find(|b| b.label() == label)
        .unwrap_or(BeautifyBg::Midnight)
}

fn parse_b64_fmt(label: &str) -> Base64Format {
    Base64Format::ALL
        .iter()
        .copied()
        .find(|f| f.label() == label)
        .unwrap_or(Base64Format::DataUrl)
}

fn parse_pdf_mode(label: &str) -> PdfPageMode {
    PdfPageMode::ALL
        .iter()
        .copied()
        .find(|m| m.label() == label)
        .unwrap_or(PdfPageMode::Fit)
}

fn parse_resize_mode(label: &str) -> ResizeMode {
    ResizeMode::ALL
        .iter()
        .copied()
        .find(|m| m.label() == label)
        .unwrap_or(ResizeMode::Fit)
}

fn parse_qr_ec(label: &str) -> QrEcLevel {
    QrEcLevel::ALL
        .iter()
        .copied()
        .find(|m| m.label() == label)
        .unwrap_or(QrEcLevel::M)
}

fn parse_rembg_model(label: &str) -> RembgModel {
    RembgModel::ALL
        .iter()
        .copied()
        .find(|m| m.label() == label)
        .unwrap_or(RembgModel::Fast)
}

fn parse_upscale_mode(label: &str) -> UpscaleMode {
    UpscaleMode::ALL
        .iter()
        .copied()
        .find(|m| m.label() == label)
        .unwrap_or(UpscaleMode::Photo)
}

fn watermark_pos_norm(pos: WatermarkPos) -> [f32; 2] {
    match pos {
        WatermarkPos::TopLeft => [0.12, 0.12],
        WatermarkPos::TopCenter => [0.5, 0.12],
        WatermarkPos::TopRight => [0.88, 0.12],
        WatermarkPos::CenterLeft => [0.12, 0.5],
        WatermarkPos::Center | WatermarkPos::Tiled => [0.5, 0.5],
        WatermarkPos::CenterRight => [0.88, 0.5],
        WatermarkPos::BottomLeft => [0.12, 0.88],
        WatermarkPos::BottomCenter => [0.5, 0.88],
        WatermarkPos::BottomRight => [0.88, 0.88],
    }
}

fn file_ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_supported_hub_file(path: &Path) -> bool {
    matches!(
        file_ext_lower(path).as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "jfif"
            | "webp"
            | "gif"
            | "bmp"
            | "tiff"
            | "tif"
            | "ico"
            | "avif"
            | "heic"
            | "heif"
            | "svg"
            | "qoi"
            | "tga"
            | "pdf"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "avi"
            | "m4v"
            | "flv"
            | "wmv"
    )
}

fn chain_targets_for(current: ToolId) -> &'static [(ToolId, &'static str)] {
    const ALL_CHAINS: &[(ToolId, &str)] = &[
        (ToolId::Compress, "Compress"),
        (ToolId::Resize, "Resize"),
        (ToolId::Crop, "Crop"),
        (ToolId::RotateStraighten, "Rotate & Straighten"),
        (ToolId::TextWatermark, "Text & Watermark"),
        (ToolId::ContrastDuotone, "Tone & Color"),
        (ToolId::BlurRedact, "Blur / Redact"),
        (ToolId::ScreenshotBeautifier, "Frame Shot"),
        (ToolId::RemoveBg, "Remove BG"),
        (ToolId::Upscale, "Upscale AI"),
        (ToolId::Ocr, "OCR Text"),
        (ToolId::Base64, "Base64"),
    ];
    // Keep list static and filter current at render time.
    let _ = current;
    ALL_CHAINS
}

fn allowed_formats_for_tool(id: ToolId) -> &'static [&'static str] {
    match id {
        ToolId::Compress => &["original", "png", "jpg", "webp"],
        ToolId::Resize => &["original", "png", "jpg", "webp", "gif"],
        ToolId::RotateStraighten | ToolId::TextWatermark => {
            &["original", "png", "jpg", "webp"]
        }
        ToolId::Crop
        | ToolId::Combine
        | ToolId::ContrastDuotone
        | ToolId::BlurRedact
        | ToolId::ScreenshotBeautifier
        | ToolId::RemoveBg
        | ToolId::Upscale => &["png", "jpg", "webp"],
        ToolId::PdfStudio => &["png", "jpg", "webp", "bmp", "tiff"],
        ToolId::GifStudio => &["png", "jpg", "webp"],
        ToolId::QrCode => &["png", "jpg", "svg", "pdf"],
        _ => &["png"],
    }
}

fn default_format_for_tool(id: ToolId) -> &'static str {
    allowed_formats_for_tool(id)[0]
}

fn is_previewable_raster_path(path: &Path) -> bool {
    matches!(
        file_ext_lower(path).as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "jfif"
            | "webp"
            | "bmp"
            | "tiff"
            | "tif"
            | "gif"
            | "svg"
            | "ico"
            | "qoi"
            | "tga"
            | "avif"
            | "heic"
            | "heif"
    )
}

fn hex_color_field<'a>(
    placeholder: &'static str,
    val: &'a str,
    fallback: [u8; 3],
    allow_transparent: bool,
    on_input: impl Fn(String) -> ImageMessage + 'a,
    p: theme::Palette,
) -> Element<'a, ImageMessage> {
    let trimmed = val.trim();
    let is_trans = allow_transparent
        && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("transparent"));
    let rgb = image_tools::parse_hex_color(trimmed, fallback);
    let swatch_bg = if is_trans {
        iced::Color::TRANSPARENT
    } else {
        iced::Color::from_rgb8(rgb[0], rgb[1], rgb[2])
    };
    row![
        container(space::horizontal())
            .width(20)
            .height(20)
            .style(move |_| container::Style {
                background: Some(iced::Background::Color(swatch_bg)),
                border: iced::Border {
                    color: p.border_strong,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            }),
        text_input(placeholder, val)
            .on_input(on_input)
            .size(12.0)
            .padding(Padding::from([6, 8]))
            .width(Length::Fill)
            .style(theme::input_style(p)),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

fn file_matches_tool_mode(
    id: ToolId,
    gif_studio_mode: &str,
    pdf_tool_mode: &str,
    path: &Path,
) -> bool {
    let ext = file_ext_lower(path);
    match id {
        ToolId::PdfStudio if pdf_tool_mode != "Images to PDF" => ext == "pdf",
        ToolId::PdfStudio => matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "jfif"
                | "webp"
                | "gif"
                | "bmp"
                | "tiff"
                | "tif"
                | "ico"
                | "avif"
                | "heic"
                | "heif"
                | "svg"
                | "qoi"
                | "tga"
        ),
        ToolId::GifStudio if gif_studio_mode == "Extract Frames" => ext == "gif",
        ToolId::GifStudio => matches!(
            ext.as_str(),
                "png"
                | "jpg"
                | "jpeg"
                | "jfif"
                | "webp"
                | "bmp"
                | "tiff"
                | "tif"
                | "ico"
                | "qoi"
                | "tga"
                | "heic"
                | "heif"
                | "avif"
                | "svg"
                | "mp4"
                | "mov"
                | "mkv"
                | "webm"
                | "avi"
                | "m4v"
                | "flv"
                | "wmv"
        ),
        ToolId::QrCode => false,
        ToolId::Compress => matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "svg"
                | "bmp"
                | "tiff"
                | "tif"
                | "ico"
                | "avif"
                | "heic"
                | "heif"
                | "qoi"
                | "tga"
        ),
        _ => matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "tiff"
                | "tif"
                | "ico"
                | "avif"
                | "heic"
                | "heif"
                | "svg"
                | "qoi"
                | "tga"
        ),
    }
}

fn file_matches_tool(id: ToolId, path: &Path) -> bool {
    file_matches_tool_mode(id, "Create GIF", "Images to PDF", path)
        || (id == ToolId::PdfStudio && file_ext_lower(path) == "pdf")
}

fn short_tile_title(id: ToolId) -> &'static str {
    match id {
        ToolId::Compress => "Compress",
        ToolId::ExifMetadata => "EXIF Data",
        ToolId::Resize => "Resize",
        ToolId::Crop => "Crop",
        ToolId::RotateStraighten => "Rotate & Level",
        ToolId::Combine => "Combine",
        ToolId::TextWatermark => "Text & Mark",
        ToolId::ContrastDuotone => "Tone & Color",
        ToolId::BlurRedact => "Blur / Redact",
        ToolId::ScreenshotBeautifier => "Frame Shot",
        ToolId::PdfStudio => "PDF Studio",
        ToolId::GifStudio => "GIF Studio",
        ToolId::QrCode => "QR Code",
        ToolId::Base64 => "Base64",
        ToolId::ColorPicker => "Color Picker",
        ToolId::Compare => "Compare",
        ToolId::Ocr => "OCR Text",
        ToolId::RemoveBg => "Remove BG",
        ToolId::Upscale => "Upscale AI",
    }
}

impl ImageWorkspace {
    pub fn new(core: Arc<AppCore>) -> Self {
        ai_ocr::cleanup_stale_ai_files_in(&core.app_data_dir);
        let rembg_ready = ai_ocr::is_rembg_ready(&core.app_data_dir);
        let rembg_hq_ready = ai_ocr::is_rembg_hq_ready(&core.app_data_dir);
        let upscale_ready = ai_ocr::is_upscale_ready(&core.app_data_dir);
        let auto_choice = OcrLangChoice {
            tag: "auto".into(),
            display: "Auto (System)".into(),
        };
        Self {
            core,
            search: String::new(),
            category: ToolCategory::All,
            active_tool: None,
            files: Vec::new(),
            staged_files: Vec::new(),
            active_preview_idx: 0,
            pasted_temps: Vec::new(),
            retired_pasted_temps: Vec::new(),
            second_file: None,
            logo_file: None,
            qr_logo_file: None,
            preview_seq: 0,
            tool_session_seq: 0,
            preview_in_flight: false,
            preview_dirty: false,
            cached_working: None,
            color_full_rgba: None,
            cached_wm_logo: None,
            orig_preview_handle: None,
            orig_preview_size: (0, 0),
            peek_original: false,
            preview_handle: None,
            preview_size: (0, 0),
            orig_size: (0, 0),
            pdf_page_count: None,
            result_preview_handle: None,
            result_split_handle: None,
            result_preview_size: (0, 0),
            result_orig_size: (0, 0),
            result_view_mode: "Split".into(),
            result_split: 0.5,
            live_compare: false,
            zoom_mode: ZoomMode::Fit,
            zoom_custom: None,
            pan: [0.0, 0.0],
            second_preview_seq: 0,
            second_orig_size: (0, 0),
            busy: false,
            job_cancel: None,
            batch_progress: None,
            error: None,
            notice: None,
            notice_seq: 0,
            results: Vec::new(),
            missing_paths: std::collections::HashSet::new(),
            text_output: String::new(),
            copied_seq: 0,
            copied_flash: false,
            copied_tag: None,

            compress_mode: "Quality %".into(),
            opt_quality: 82,
            opt_format: "original".into(),
            opt_target_kb: "200".into(),
            kb_format: "jpg".into(),
            gif_colors: "128".into(),
            gif_scale: 100,
            exif_rows: Vec::new(),
            compress_est_seq: 0,
            compress_est_latest: Arc::new(AtomicU64::new(0)),
            compress_est: None,
            compress_est_loading: false,
            compress_source_cache: Arc::new(std::sync::Mutex::new(None)),

            resize_w: String::new(),
            resize_h: String::new(),
            resize_pct: String::new(),
            resize_mode: ResizeMode::Fit.label().into(),
            resize_no_upscale: false,
            crop_rect: [0.1, 0.1, 0.8, 0.8],
            crop_aspect: "Free".into(),
            crop_circle: false,
            crop_x_str: String::new(),
            crop_y_str: String::new(),
            crop_w_str: String::new(),
            crop_h_str: String::new(),
            rotate_deg: 0,
            flip_h: false,
            flip_v: false,
            straighten_angle: 0.0,
            straighten_auto_crop: true,
            straighten_bg: "transparent".into(),
            combine_mode: "Horizontal".into(),
            combine_cols: "2".into(),
            combine_spacing: "12".into(),
            combine_match_size: true,
            combine_bg: "transparent".into(),
            combine_show_preview: false,

            wm_kind: "Text".into(),
            wm_text: "© Hustfy".into(),
            wm_opacity: 0.55,
            wm_scale: 6.0,
            wm_angle: 0.0,
            wm_pos: WatermarkPos::BottomRight.label().into(),
            wm_custom_pos: None,
            wm_color: "#FFFFFF".into(),
            wm_backdrop: false,
            date_custom: String::new(),
            date_style: "90s Film".into(),
            tone_brightness: 0.0,
            tone_contrast: 0.0,
            tone_saturation: 0.0,
            tone_exposure: 0.0,
            tone_warmth: 0.0,
            tone_sharpen: 0.0,
            tone_invert: false,
            tone_duotone: "None".into(),
            redact_boxes: Vec::new(),
            redact_kind: "Blur".into(),
            redact_strength: 14,
            beautify_pad: 64,
            beautify_radius: 14,
            beautify_shadow: true,
            beautify_dots: true,
            beautify_bg: BeautifyBg::Midnight.label().into(),

            pdf_page_mode: PdfPageMode::Fit.label().into(),
            pdf_margin: "24".into(),
            pdf_tool_mode: "Render Pages".into(),
            pdf_pages_spec: "all".into(),
            pdf_dpi: "200".into(),
            pdf_zip: true,
            gif_studio_mode: "Create GIF".into(),
            gif_fps: 8,
            gif_max_w: "640".into(),

            qr_text: "https://github.com/hngoos/hustfy".into(),
            qr_fg: "#111111".into(),
            qr_bg: "#FFFFFF".into(),
            qr_size: "512".into(),
            qr_ec: QrEcLevel::M.label().into(),
            b64_mode: "Encode".into(),
            b64_fmt: Base64Format::DataUrl.label().into(),
            b64_input: String::new(),
            picked_point: None,
            picked_color: None,
            hover_point: None,
            hover_color: None,
            palette: Vec::new(),
            compare_view: "Split".into(),
            compare_split: 0.5,
            compare_opacity: 0.5,
            compare_a_working: None,
            compare_b_working: None,
            compare_b_overlay_handle: None,
            compare_diff: None,
            compare_similarity: None,
            compare_psnr: None,
            compare_ssim: None,

            #[cfg(debug_assertions)]
            qa_pending: None,
            ocr_langs: vec![auto_choice.clone()],
            ocr_lang: auto_choice,
            ocr_actual_lang: String::new(),
            ocr_content: text_editor::Content::new(),
            rembg_ready,
            rembg_hq_ready,
            upscale_ready,
            ai_installing: None,
            ai_uninstalling: false,
            ai_install_progress: 0.0,
            ai_install_stage: String::new(),
            rembg_model: RembgModel::Fast.label().into(),
            rembg_solid: false,
            rembg_hex: "#FFFFFF".into(),
            upscale_scale: "4x".into(),
            upscale_mode: UpscaleMode::Photo.label().into(),
        }
    }

    #[cfg(debug_assertions)]
    pub fn qa_open_image(&mut self, path: PathBuf, tool: &str, demo: bool) -> Task<ImageMessage> {
        let t = tool.to_ascii_lowercase();
        if t == "hub" {
            self.active_tool = None;
            return Task::none();
        }
        self.qa_pending = Some((t.clone(), demo));
        let id = match t.as_str() {
            "color" => ToolId::ColorPicker,
            "redact" | "blur_redact" => ToolId::BlurRedact,
            "resize" => ToolId::Resize,
            "crop" => ToolId::Crop,
            "watermark" | "text_watermark" => ToolId::TextWatermark,
            "upscale" => ToolId::Upscale,
            "base64" => ToolId::Base64,
            "pdf_studio" | "pdfstudio" => ToolId::PdfStudio,
            _ => ToolId::ColorPicker,
        };
        let t1 = self.update(ImageMessage::OpenTool(id));
        if id == ToolId::PdfStudio && path.is_file() {
            self.pdf_tool_mode = if file_ext_lower(&path) == "pdf" {
                "Render Pages".into()
            } else {
                "Images to PDF".into()
            };
        }
        if path.is_file() {
            let t2 = self.ingest_files(vec![path]);
            return Task::batch([t1, t2]);
        }
        t1
    }

    pub fn has_active_tool(&self) -> bool {
        self.active_tool.is_some()
    }

    pub fn is_busy(&self) -> bool {
        self.busy || self.ai_uninstalling
    }

    pub fn set_error(&mut self, msg: String) {
        self.error = Some(msg);
    }

    pub fn is_installing_ai(&self) -> bool {
        self.ai_installing.is_some()
    }

    pub fn result_paths(&self) -> Vec<String> {
        self.results.iter().map(|r| r.path.clone()).collect()
    }

    pub fn set_missing_paths(&mut self, missing: std::collections::HashSet<String>) {
        self.missing_paths = missing;
    }

    pub fn cancel_active_work(&mut self) {
        if let Some(c) = &self.job_cancel {
            c.store(true, Ordering::Release);
        }
        ai_ocr::cancel_ai_install();
    }

    pub fn on_batch_progress(&mut self, session: u64, done: usize, total: usize, current: String) {
        if session == self.tool_session_seq && self.busy {
            self.batch_progress = Some((done, total, current));
        }
    }

    pub fn accepts_ctrl_v_image(&self) -> bool {
        if self.is_busy() {
            return false;
        }
        !matches!(self.active_tool, Some(ToolId::QrCode))
            && !(self.active_tool == Some(ToolId::PdfStudio) && self.pdf_tool_mode != "Images to PDF")
            && !(self.active_tool == Some(ToolId::Base64) && self.b64_mode == "Decode")
            && !(self.active_tool == Some(ToolId::GifStudio)
                && self.gif_studio_mode == "Extract Frames")
    }

    pub fn search_input_id() -> iced::widget::Id {
        iced::widget::Id::new("image-hub-search")
    }

    pub fn open_with_files(&mut self, files: Vec<PathBuf>) -> Task<ImageMessage> {
        let valid: Vec<PathBuf> = files.into_iter().filter(|p| is_supported_hub_file(p)).collect();
        if valid.is_empty() {
            return Task::none();
        }
        if !self.is_busy() {
            self.cancel_active_work();
            self.files.clear();
            self.cleanup_pasted_temps();
            self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
            self.active_tool = None;
            self.active_preview_idx = 0;
            self.error = None;
            self.results.clear();
            self.clear_result_preview();
            self.release_memory();
        }
        self.clear_staged_temps();
        self.staged_files = valid;
        Task::none()
    }

    pub fn handle_run_shortcut(&mut self) -> Task<ImageMessage> {
        if let Some(tool) = self.active_tool {
            if !self.is_busy() && !matches!(tool, ToolId::ColorPicker | ToolId::Compare) {
                return self.update(ImageMessage::Run);
            }
        }
        Task::none()
    }

    pub fn handle_copy_shortcut(&mut self) -> Task<ImageMessage> {
        if let Some(tool) = self.active_tool {
            if tool == ToolId::Ocr {
                let txt = self.ocr_content.text();
                if !txt.trim().is_empty() {
                    return self.update(ImageMessage::CopyText(txt));
                }
            }
            if tool == ToolId::Base64 && self.b64_mode == "Encode" && !self.text_output.is_empty() {
                return self.update(ImageMessage::CopyText(self.text_output.clone()));
            }
            if tool == ToolId::ColorPicker {
                if let Some(sc) = &self.picked_color {
                    return self.update(ImageMessage::CopyText(sc.hex.clone()));
                }
            }
        }
        if self.results.len() == 1 && self.results[0].is_raster {
            return self.update(ImageMessage::CopyImageFile(self.results[0].path.clone()));
        }
        Task::none()
    }

    fn clear_staged_temps(&mut self) {
        let old = std::mem::take(&mut self.staged_files);
        let active = &self.files;
        let retired = &mut self.retired_pasted_temps;
        self.pasted_temps.retain(|tp| {
            if old.contains(tp) && !active.contains(tp) {
                Self::remove_or_retire_temp(retired, tp.clone());
                false
            } else {
                true
            }
        });
    }

    fn remove_or_retire_temp(retired: &mut Vec<PathBuf>, p: PathBuf) {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                if !retired.contains(&p) {
                    retired.push(p);
                }
            }
        }
    }

    pub fn active_pasted_temp_paths(&self) -> Vec<PathBuf> {
        let mut keep = Vec::new();
        for p in &self.pasted_temps {
            if self.files.contains(p)
                || self.staged_files.contains(p)
                || self.second_file.as_ref() == Some(p)
            {
                keep.push(p.clone());
            }
        }
        keep
    }

    fn cleanup_pasted_temps(&mut self) {
        self.retired_pasted_temps.retain(|p| match std::fs::remove_file(p) {
            Ok(()) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        });
        let removed = std::mem::take(&mut self.pasted_temps);
        if !removed.is_empty() {
            self.files.retain(|f| !removed.contains(f));
            self.staged_files.retain(|f| !removed.contains(f));
            if self
                .second_file
                .as_ref()
                .is_some_and(|s| removed.contains(s))
            {
                self.second_file = None;
                self.second_orig_size = (0, 0);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
                self.compare_b_working = None;
                self.compare_b_overlay_handle = None;
            }
            if self.files.is_empty() {
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.picked_point = None;
                self.picked_color = None;
                self.palette.clear();
                self.results.clear();
                self.exif_rows.clear();
                self.redact_boxes.clear();
                self.text_output.clear();
                self.ocr_content = text_editor::Content::new();
                self.pdf_page_count = None;
            }
        }
        for p in removed {
            Self::remove_or_retire_temp(&mut self.retired_pasted_temps, p);
        }
    }

    pub fn on_tool_install_progress(&mut self, name: String, progress: f32, stage: String) {
        if self.ai_install_stage != "Cancelling..."
            && self.ai_installing.as_deref() == Some(name.as_str())
        {
            self.ai_install_progress = progress;
            self.ai_install_stage = stage;
        }
    }

    pub fn handle_undo(&mut self) -> Task<ImageMessage> {
        if self.active_tool == Some(ToolId::BlurRedact) && !self.redact_boxes.is_empty() && !self.busy {
            return self.update(ImageMessage::UndoRedact);
        }
        Task::none()
    }

    pub fn handle_paste_image(&mut self) -> Task<ImageMessage> {
        if self.is_busy() {
            return Task::none();
        }
        let worker_guard = ImageWorkerGuard::new();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let _w = worker_guard;
                    let img = image_tools::read_clipboard_image()?;
                    let tmp = std::env::temp_dir().join(format!("hustfy-clip-{}.png", Uuid::new_v4()));
                    image_tools::save_image_format(&img, &tmp, "png", 100)?;
                    Ok(tmp)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            },
            ImageMessage::ImagePasted,
        )
    }

    fn show_notice(&mut self, msg: impl Into<String>) -> Task<ImageMessage> {
        self.notice_seq = self.notice_seq.wrapping_add(1);
        let seq = self.notice_seq;
        self.notice = Some(msg.into());
        Task::perform(
            async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                seq
            },
            ImageMessage::ClearNotice,
        )
    }

    fn zoom_factor(&self) -> f32 {
        if let Some(z) = self.zoom_custom {
            return z.clamp(1.0, 8.0);
        }
        match self.zoom_mode {
            ZoomMode::Fit => 1.0,
            ZoomMode::Actual100 => {
                let max_e = self.orig_size.0.max(self.orig_size.1).max(1) as f32;
                (max_e / 480.0).clamp(1.25, 5.0)
            }
            ZoomMode::Zoom200 => {
                let max_e = self.orig_size.0.max(self.orig_size.1).max(1) as f32;
                (max_e / 240.0).clamp(2.0, 8.0)
            }
        }
    }

    fn zoom_pct_label(&self) -> Option<String> {
        let z = self.zoom_factor();
        (self.zoom_custom.is_some() || self.zoom_mode != ZoomMode::Fit)
            .then(|| format!("{:.0}%", (z * 100.0).round()))
    }

    fn fit_contain_rgba(src: &image::DynamicImage, tw: u32, th: u32) -> Vec<u8> {
        let mut canvas = image::RgbaImage::new(tw.max(1), th.max(1));
        if src.width() == 0 || src.height() == 0 {
            return canvas.into_raw();
        }
        let scale = (tw as f32 / src.width() as f32).min(th as f32 / src.height() as f32);
        let rw = ((src.width() as f32 * scale).round() as u32).clamp(1, tw.max(1));
        let rh = ((src.height() as f32 * scale).round() as u32).clamp(1, th.max(1));
        let resized = if rw == src.width() && rh == src.height() {
            src.to_rgba8()
        } else {
            image_tools::resize_premultiplied(src, rw, rh, image::imageops::FilterType::Triangle)
                .to_rgba8()
        };
        let ox = ((tw.saturating_sub(rw)) / 2) as i64;
        let oy = ((th.saturating_sub(rh)) / 2) as i64;
        image::imageops::overlay(&mut canvas, &resized, ox, oy);
        canvas.into_raw()
    }

    fn rebuild_compare_buffers(&mut self) {
        let (Some(a), Some(b)) = (&self.compare_a_working, &self.compare_b_working) else {
            self.compare_b_overlay_handle = None;
            return;
        };
        let (aw, ah) = (a.width(), a.height());
        let b_rgba = Self::fit_contain_rgba(b.as_ref(), aw, ah);
        self.compare_b_overlay_handle = Some(iced_image::Handle::from_rgba(aw, ah, b_rgba));
    }

    fn clear_result_preview(&mut self) {
        self.result_preview_handle = None;
        self.result_split_handle = None;
        self.result_preview_size = (0, 0);
        self.result_orig_size = (0, 0);
        self.result_view_mode = "Split".into();
        self.result_split = 0.5;
        self.live_compare = false;
    }

    pub fn reload_active_previews(&mut self) -> Task<ImageMessage> {
        let Some(tool) = self.active_tool else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        if tool == ToolId::TextWatermark && self.cached_wm_logo.is_none() {
            if let Some(lp) = self.logo_file.clone() {
                tasks.push(Task::perform(
                    async move {
                        let lp_ret = lp.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            image_tools::load_image_oriented(&lp).map(Arc::new)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (lp_ret, res)
                    },
                    |(path, res)| ImageMessage::WmLogoLoaded { path, res },
                ));
            }
        }
        let show_result_only = ((tool == ToolId::Combine && self.combine_show_preview)
            || (tool == ToolId::Base64 && self.b64_mode == "Decode"))
            && self
                .results
                .first()
                .map(|r| PathBuf::from(&r.path))
                .is_some_and(|p| p.is_file() && is_previewable_raster_path(&p));
        if show_result_only || is_raster_result_tool(tool) {
            let pick_res = self
                .results
                .get(self.active_preview_idx)
                .or_else(|| self.results.first());
            if let Some(pp) = pick_res
                .map(|r| PathBuf::from(&r.path))
                .filter(|p| p.is_file() && is_previewable_raster_path(p))
            {
                let session = self.tool_session_seq;
                tasks.push(Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let img = image_tools::load_image_oriented(&pp)?;
                            Ok(make_preview(&img, 960))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (session, res)
                    },
                    |(session, res)| ImageMessage::ResultPreviewLoaded { session, res },
                ));
            }
        }
        if !show_result_only && (tool == ToolId::QrCode || !self.files.is_empty()) {
            tasks.push(self.run_tool_loaders(tool));
        }
        if tool == ToolId::Compare && self.files.is_empty() {
            if let Some(b_path) = self.second_file.clone() {
                tasks.push(self.load_second_preview(b_path));
            }
        }
        Task::batch(tasks)
    }

    pub fn set_peek_original(&mut self, active: bool) {
        self.peek_original = active && self.orig_preview_handle.is_some();
    }

    pub fn can_peek_with_space(&self) -> bool {
        self.orig_preview_handle.is_some()
            && !self.is_busy()
            && (self.result_preview_handle.is_some()
                || self.active_tool.is_some_and(is_live_diff_tool))
    }

    fn format_bytes_short(bytes: u64) -> String {
        const KB: f64 = 1024.0;
        const MB: f64 = KB * 1024.0;
        let b = bytes as f64;
        if b >= MB {
            format!("{:.2} MB", b / MB)
        } else if b >= KB {
            format!("{:.0} KB", b / KB)
        } else {
            format!("{} B", bytes)
        }
    }

    fn schedule_compress_estimate(&mut self) -> Task<ImageMessage> {
        self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
        self.compress_est_latest
            .store(self.compress_est_seq, Ordering::Release);
        if self.active_tool != Some(ToolId::Compress) || self.compress_mode != "Quality %" {
            self.compress_est = None;
            self.compress_est_loading = false;
            return Task::none();
        }
        let Some(path) = self.active_preview_file() else {
            self.compress_est = None;
            self.compress_est_loading = false;
            return Task::none();
        };
        let ext = file_ext_lower(&path);
        if matches!(ext.as_str(), "gif" | "svg") {
            self.compress_est = None;
            self.compress_est_loading = false;
            return Task::none();
        }
        let orig_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if orig_bytes == 0 {
            self.compress_est = None;
            self.compress_est_loading = false;
            return Task::none();
        }
        let seq = self.compress_est_seq;
        let latest = Arc::clone(&self.compress_est_latest);
        let quality = self.opt_quality;
        let fmt_override = (self.opt_format != "original" && !self.opt_format.is_empty())
            .then(|| self.opt_format.clone());
        let cache_slot = Arc::clone(&self.compress_source_cache);
        self.compress_est_loading = true;
        Task::perform(
            async move {
                tokio::time::sleep(Duration::from_millis(160)).await;
                if latest.load(Ordering::Acquire) != seq {
                    return (seq, None);
                }
                let res = tokio::task::spawn_blocking(move || {
                    if latest.load(Ordering::Acquire) != seq {
                        return None;
                    }
                    let cached_full = hustfy_lib::state::lock_unpoison(&cache_slot)
                        .as_ref()
                        .filter(|(p, sz, _)| *p == path && *sz == orig_bytes)
                        .map(|(_, _, img)| Arc::clone(img));
                    let full_img = match cached_full {
                        Some(im) => im,
                        None => {
                            let loaded = Arc::new(image_tools::load_image_oriented(&path).ok()?);
                            *hustfy_lib::state::lock_unpoison(&cache_slot) =
                                Some((path.clone(), orig_bytes, Arc::clone(&loaded)));
                            loaded
                        }
                    };
                    let est = optimize::estimate_compress_bytes(
                        &full_img,
                        &ext,
                        fmt_override.as_deref(),
                        quality,
                    )
                    .ok()?;
                    let same_fmt = fmt_override.as_deref().is_none_or(|f| {
                        let a = if f.eq_ignore_ascii_case("jpeg") { "jpg" } else { f };
                        let b = if ext.eq_ignore_ascii_case("jpeg") { "jpg" } else { ext.as_str() };
                        a.eq_ignore_ascii_case(b)
                    });
                    let est = if same_fmt { est.min(orig_bytes) } else { est };
                    Some((orig_bytes, est))
                })
                .await
                .ok()
                .flatten();
                (seq, res)
            },
            |(seq, res)| ImageMessage::CompressEstimateReady { seq, res },
        )
    }

    pub fn release_memory(&mut self) {
        self.preview_in_flight = false;
        self.preview_dirty = false;
        self.cached_working = None;
        self.color_full_rgba = None;
        self.cached_wm_logo = None;
        self.orig_preview_handle = None;
        self.orig_preview_size = (0, 0);
        self.peek_original = false;
        *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
        self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
        self.compress_est_latest
            .store(self.compress_est_seq, Ordering::Release);
        self.compress_est = None;
        self.compress_est_loading = false;
        self.preview_handle = None;
        self.result_preview_handle = None;
        self.result_split_handle = None;
        self.compare_a_working = None;
        self.compare_b_working = None;
        self.compare_b_overlay_handle = None;
        self.compare_diff = None;
        self.compare_similarity = None;
        self.compare_psnr = None;
        self.compare_ssim = None;
        self.b64_input.clear();
        ai_ocr::try_clear_rembg_session();
    }

    fn sync_crop_inputs(&mut self) {
        let (ow, oh) = self.orig_size;
        if ow == 0 || oh == 0 {
            return;
        }
        let x = (self.crop_rect[0] * ow as f32).round() as u32;
        let y = (self.crop_rect[1] * oh as f32).round() as u32;
        let w = (self.crop_rect[2] * ow as f32).round().max(1.0) as u32;
        let h = (self.crop_rect[3] * oh as f32).round().max(1.0) as u32;
        self.crop_x_str = x.to_string();
        self.crop_y_str = y.to_string();
        self.crop_w_str = w.to_string();
        self.crop_h_str = h.to_string();
    }

    pub fn handle_file_dropped(&mut self, path: PathBuf) -> Task<ImageMessage> {
        if self.is_busy() {
            return Task::none();
        }
        if self.active_tool.is_none() {
            if !is_supported_hub_file(&path) {
                self.error = Some("Selected file type is not supported by Image tools".into());
                return Task::none();
            }
            if !self.staged_files.iter().any(|p| p == &path) {
                self.staged_files.push(path);
            }
            self.error = None;
            return Task::none();
        }
        self.ingest_files(vec![path])
    }

    fn reset_for_tool(&mut self, id: ToolId) {
        self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
        self.busy = false;
        self.job_cancel = None;
        self.batch_progress = None;
        self.active_tool = Some(id);
        self.error = None;
        self.results.clear();
        self.clear_result_preview();
        self.text_output.clear();
        self.b64_input.clear();
        self.hover_point = None;
        self.hover_color = None;
        self.ocr_actual_lang.clear();
        self.ocr_content = text_editor::Content::new();
        self.exif_rows.clear();
        self.orig_preview_handle = None;
        self.orig_preview_size = (0, 0);
        self.peek_original = false;
        self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
        self.compress_est_latest
            .store(self.compress_est_seq, Ordering::Release);
        self.compress_est = None;
        self.compress_est_loading = false;
        *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
        self.preview_handle = None;
        self.preview_in_flight = false;
        self.preview_dirty = false;
        self.color_full_rgba = None;
        self.compare_a_working = None;
        self.compare_b_working = None;
        self.compare_b_overlay_handle = None;
        self.compare_diff = None;
        self.compare_similarity = None;
        self.compare_psnr = None;
        self.compare_ssim = None;
        self.second_file = None;
        self.second_orig_size = (0, 0);
        self.combine_show_preview = false;
        self.pdf_page_count = None;
        self.redact_boxes.clear();
        self.zoom_mode = ZoomMode::Fit;
        self.zoom_custom = None;
        self.pan = [0.0, 0.0];
        self.active_preview_idx = 0;
        self.opt_format = default_format_for_tool(id).into();
        let mode_str = self.gif_studio_mode.clone();
        let pdf_mode_str = self.pdf_tool_mode.clone();
        self.files
            .retain(|p| file_matches_tool_mode(id, &mode_str, &pdf_mode_str, p));
        if !self.tool_accepts_multiple_current(id) && self.files.len() > 1 {
            self.files.truncate(1);
        }
        let mut keep_files = self.files.clone();
        for p in &self.staged_files {
            if !keep_files.contains(p) {
                keep_files.push(p.clone());
            }
        }
        let retired = &mut self.retired_pasted_temps;
        self.pasted_temps.retain(|p| {
            if keep_files.contains(p) {
                true
            } else {
                Self::remove_or_retire_temp(retired, p.clone());
                false
            }
        });
        if self.files.is_empty() {
            self.cached_working = None;
            self.picked_point = None;
            self.picked_color = None;
            self.palette.clear();
            self.orig_size = (0, 0);
            self.preview_size = (0, 0);
        }
    }

    pub fn output_dir(&self) -> PathBuf {
        PathBuf::from(hustfy_lib::state::lock_unpoison(&self.core.config).download_dir.clone())
    }

    pub fn output_dir_for(&self, _input: Option<&Path>) -> PathBuf {
        self.output_dir()
    }

    pub fn refresh_ai_ready(&mut self) {
        self.rembg_ready = ai_ocr::is_rembg_ready(&self.core.app_data_dir);
        self.rembg_hq_ready = ai_ocr::is_rembg_hq_ready(&self.core.app_data_dir);
        self.upscale_ready = ai_ocr::is_upscale_ready(&self.core.app_data_dir);
    }

    fn tool_accepts_multiple_current(&self, id: ToolId) -> bool {
        if id == ToolId::GifStudio {
            return self.gif_studio_mode != "Extract Frames";
        }
        if id == ToolId::PdfStudio {
            return self.pdf_tool_mode == "Images to PDF";
        }
        Self::tool_accepts_multiple(id)
    }

    fn tool_accepts_multiple(id: ToolId) -> bool {
        matches!(
            id,
            ToolId::Compress
                | ToolId::ExifMetadata
                | ToolId::Resize
                | ToolId::RotateStraighten
                | ToolId::Combine
                | ToolId::TextWatermark
                | ToolId::PdfStudio
                | ToolId::GifStudio
                | ToolId::RemoveBg
                | ToolId::Upscale
        )
    }

    fn active_preview_file(&self) -> Option<PathBuf> {
        if self.files.is_empty() {
            None
        } else {
            let idx = self.active_preview_idx.min(self.files.len() - 1);
            self.files.get(idx).cloned()
        }
    }

    fn load_second_preview(&mut self, p: PathBuf) -> Task<ImageMessage> {
        self.second_file = Some(p.clone());
        self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
        let seq = self.second_preview_seq;
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    let img = image_tools::load_image_oriented(&p)?;
                    Ok(make_preview(&img, 960))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (seq, res)
            },
            |(seq, res)| ImageMessage::SecondPreviewLoaded { seq, res },
        )
    }

    fn ingest_files(&mut self, incoming: Vec<PathBuf>) -> Task<ImageMessage> {
        if incoming.is_empty() {
            return Task::none();
        }
        let Some(tool) = self.active_tool else {
            return Task::none();
        };
        let filtered: Vec<PathBuf> = incoming
            .into_iter()
            .filter(|p| file_matches_tool_mode(tool, &self.gif_studio_mode, &self.pdf_tool_mode, p))
            .collect();
        if filtered.is_empty() {
            self.error = Some("Selected file type is not supported by this tool".into());
            return Task::none();
        }
        self.clear_result_preview();
        self.zoom_mode = ZoomMode::Fit;
        self.zoom_custom = None;
        self.pan = [0.0, 0.0];
        if tool == ToolId::Compare {
            self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
            self.error = None;
            self.results.clear();
            self.compare_diff = None;
            self.compare_similarity = None;
            self.compare_psnr = None;
            self.compare_ssim = None;
            self.preview_in_flight = false;
            self.preview_dirty = false;
            if filtered.len() >= 2 {
                self.files = vec![filtered[0].clone()];
                let b_path = filtered[1].clone();
                let load_a = self.refresh_preview();
                let load_b = self.load_second_preview(b_path);
                let diff = self.refresh_compare_diff();
                return Task::batch([load_a, load_b, diff]);
            }
            if self.files.len() == 1 && self.second_file.is_none() {
                let b_path = filtered[0].clone();
                let load_b = self.load_second_preview(b_path);
                return Task::batch([load_b, self.refresh_compare_diff()]);
            }
            self.files = vec![filtered[0].clone()];
            return self.run_tool_loaders(tool);
        }
        if self.tool_accepts_multiple_current(tool) {
            for p in filtered {
                if !self.files.iter().any(|x| x == &p) {
                    self.files.push(p);
                }
            }
        } else {
            self.files = vec![filtered[0].clone()];
            self.active_preview_idx = 0;
        }
        if self.active_preview_idx >= self.files.len() {
            self.active_preview_idx = 0;
        }
        self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
        self.combine_show_preview = false;
        self.error = None;
        self.results.clear();
        self.text_output.clear();
        self.b64_input.clear();
        self.hover_point = None;
        self.hover_color = None;
        self.ocr_actual_lang.clear();
        self.ocr_content = text_editor::Content::new();
        self.color_full_rgba = None;
        self.redact_boxes.clear();
        self.picked_point = None;
        self.picked_color = None;
        self.hover_point = None;
        self.hover_color = None;
        self.palette.clear();
        self.pdf_page_count = None;
        self.preview_in_flight = false;
        self.preview_dirty = false;

        self.run_tool_loaders(tool)
    }

    fn run_tool_loaders(&mut self, tool: ToolId) -> Task<ImageMessage> {
        let mut tasks = Vec::new();
        let session = self.tool_session_seq;
        if tool == ToolId::QrCode {
            tasks.push(self.refresh_qr_preview());
            return Task::batch(tasks);
        }
        let Some(first) = self.active_preview_file() else {
            return Task::none();
        };
        if tool == ToolId::ExifMetadata {
            let f = first.clone();
            tasks.push(Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || optimize::read_exif_metadata(&f))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::ExifLoaded { session, res },
            ));
            return Task::batch(tasks);
        }
        if tool == ToolId::Base64 {
            if self.b64_mode == "Encode" && !self.busy {
                let f = first.clone();
                let fmt = parse_b64_fmt(&self.b64_fmt);
                self.busy = true;
                let worker_guard = ImageWorkerGuard::new();
                tasks.push(Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let _w = worker_guard;
                            utilities::encode_image_base64(&f, fmt)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (session, res)
                    },
                    |(session, res)| ImageMessage::TextOutputReady { session, res },
                ));
            }
            return Task::batch(tasks);
        }
        if tool == ToolId::PdfStudio && self.pdf_tool_mode != "Images to PDF" {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
            self.preview_in_flight = false;
            self.preview_dirty = false;
            let f = first.clone();
            tasks.push(Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || pdf_gif::pdf_preview_page1(&f))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    (seq, res)
                },
                |(seq, res)| ImageMessage::PdfPreviewLoaded { seq, res },
            ));
            return Task::batch(tasks);
        }
        let skip_preview = (tool == ToolId::PdfStudio && self.pdf_tool_mode == "Images to PDF")
            || (tool == ToolId::GifStudio && self.gif_studio_mode != "Extract Frames")
            || (tool == ToolId::Combine && !self.combine_show_preview);
        if !skip_preview {
            tasks.push(self.refresh_preview());
        }
        if tool == ToolId::ColorPicker {
            let f = first.clone();
            let f_full = first.clone();
            tasks.push(Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let img = image_tools::load_image_oriented(&f)?;
                        let sample = utilities::sample_color_at(&img, 0.5, 0.5);
                        let pal = utilities::extract_dominant_palette_ex(&img, 8);
                        Ok((Arc::new(img), sample, pal))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    (session, f_full, res)
                },
                |(session, path, res)| ImageMessage::ColorFullLoaded { session, path, res },
            ));
        }
        if tool == ToolId::Compare {
            if let Some(b_path) = self.second_file.clone() {
                if self.compare_b_working.is_none() {
                    tasks.push(self.load_second_preview(b_path));
                }
                tasks.push(self.refresh_compare_diff());
            }
        }
        Task::batch(tasks)
    }

    fn refresh_qr_preview(&mut self) -> Task<ImageMessage> {
        let content = self.qr_text.clone();
        if content.trim().is_empty() {
            return Task::none();
        }
        if self.preview_in_flight {
            self.preview_dirty = true;
            return Task::none();
        }
        let fg = self.qr_fg.clone();
        let bg = self.qr_bg.clone();
        let ec = parse_qr_ec(&self.qr_ec);
        let logo = self.qr_logo_file.clone();
        self.preview_seq = self.preview_seq.wrapping_add(1);
        let seq = self.preview_seq;
        self.preview_in_flight = true;
        self.preview_dirty = false;
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    utilities::render_qr_preview_ex(&content, &fg, &bg, ec, logo.as_deref())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (seq, res)
            },
            |(seq, res)| ImageMessage::QrPreviewLoaded { seq, res },
        )
    }

    fn refresh_preview(&mut self) -> Task<ImageMessage> {
        let Some(tool) = self.active_tool else {
            return Task::none();
        };
        let Some(first) = self.active_preview_file() else {
            self.preview_handle = None;
            self.cached_working = None;
            self.preview_in_flight = false;
            self.preview_dirty = false;
            return Task::none();
        };
        let ext = first
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            ext.as_str(),
            "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "flv" | "wmv" | "pdf"
        ) {
            return Task::none();
        }

        let cached = self
            .cached_working
            .as_ref()
            .filter(|(p, _, _, _)| p == &first)
            .map(|(_, img, ow, oh)| (Arc::clone(img), *ow, *oh));
        if cached.is_none() {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
            self.preview_in_flight = true;
            self.preview_dirty = false;
            let f_load = first.clone();
            let f_ret = first;
            let worker_guard = ImageWorkerGuard::new();
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let _w = worker_guard;
                        let base = image_tools::load_image_oriented(&f_load)?;
                        let ow = base.width();
                        let oh = base.height();
                        let working = if ow > 960 || oh > 960 {
                            base.resize(960, 960, image::imageops::FilterType::Triangle)
                        } else {
                            base
                        };
                        Ok((Arc::new(working), ow, oh))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    (seq, f_ret, res)
                },
                |(seq, path, res)| ImageMessage::SourceLoaded { seq, path, res },
            );
        }

        if self.preview_in_flight {
            self.preview_dirty = true;
            return Task::none();
        }
        self.preview_seq = self.preview_seq.wrapping_add(1);
        let seq = self.preview_seq;
        self.preview_in_flight = true;
        self.preview_dirty = false;

        let (working_arc, orig_w, orig_h) = cached.unwrap();
        let brightness = self.tone_brightness;
        let contrast = self.tone_contrast;
        let saturation = self.tone_saturation;
        let exposure = self.tone_exposure;
        let warmth = self.tone_warmth;
        let sharpen = self.tone_sharpen;
        let invert = self.tone_invert;
        let duotone = duotone_stops(&self.tone_duotone);
        let straighten_angle = self.straighten_angle;
        let straighten_crop = self.straighten_auto_crop;
        let straighten_bg = parse_opt_bg_rgb(&self.straighten_bg);
        let rotate_deg = self.rotate_deg;
        let flip_h = self.flip_h;
        let flip_v = self.flip_v;
        let redact_boxes = self.redact_boxes.clone();
        let beautify_pad = self.beautify_pad;
        let beautify_radius = self.beautify_radius;
        let beautify_shadow = self.beautify_shadow;
        let beautify_dots = self.beautify_dots;
        let beautify_bg = parse_beautify_bg(&self.beautify_bg);
        let wm_kind = self.wm_kind.clone();
        let wm_text = self.wm_text.clone();
        let wm_logo = self.logo_file.clone();
        let wm_logo_img = wm_logo.as_ref().and_then(|lp| {
            self.cached_wm_logo
                .as_ref()
                .filter(|(p, _)| p == lp)
                .map(|(_, im)| Arc::clone(im))
        });
        let wm_opacity = self.wm_opacity;
        let wm_scale = self.wm_scale;
        let wm_angle = self.wm_angle;
        let wm_pos = parse_pos(&self.wm_pos);
        let wm_custom_pos = self.wm_custom_pos;
        let wm_color = image_tools::parse_hex_color(&self.wm_color, [255, 255, 255]);
        let wm_backdrop = self.wm_backdrop;
        let date_custom = self.date_custom.clone();
        let date_style = if self.date_style == "Clean Minimal" {
            DateStampStyle::CleanMinimal
        } else {
            DateStampStyle::Film90s
        };

        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || -> Result<PreviewBitmap, String> {
                    let working = working_arc.as_ref();
                    let rendered = match tool {
                        ToolId::ContrastDuotone => edit::apply_contrast_duotone_img_ex(
                            working, brightness, contrast, saturation, exposure, warmth, sharpen,
                            invert, duotone,
                        ),
                        ToolId::RotateStraighten => {
                            let mut im = working.clone();
                            im = match ((rotate_deg % 360) + 360) % 360 {
                                90 => im.rotate90(),
                                180 => im.rotate180(),
                                270 => im.rotate270(),
                                _ => im,
                            };
                            if flip_h {
                                im = im.fliph();
                            }
                            if flip_v {
                                im = im.flipv();
                            }
                            if straighten_angle.abs() >= 0.05 {
                                geometry::apply_straighten_img_bg(
                                    &im,
                                    straighten_angle,
                                    straighten_crop,
                                    straighten_bg,
                                )
                            } else {
                                im
                            }
                        }
                        ToolId::BlurRedact => edit::apply_redactions_img(working, &redact_boxes),
                        ToolId::ScreenshotBeautifier => {
                            let scale = working.width() as f32 / orig_w.max(1) as f32;
                            let p_pad = ((beautify_pad as f32 * scale).round() as u32).max(4);
                            let p_rad = if beautify_radius == 0 {
                                0
                            } else {
                                ((beautify_radius as f32 * scale).round() as u32).max(1)
                            };
                            edit::apply_beautify_img_scaled(
                                working, p_pad, p_rad, beautify_shadow, beautify_dots, beautify_bg,
                                scale,
                            )
                        }
                        ToolId::TextWatermark => match wm_kind.as_str() {
                            "Date Stamp" => {
                                let custom = (!date_custom.trim().is_empty())
                                    .then_some(date_custom.as_str());
                                let eff_pos = if wm_pos == WatermarkPos::Tiled {
                                    WatermarkPos::BottomRight
                                } else {
                                    wm_pos
                                };
                                edit::apply_date_stamp_img(
                                    working,
                                    Some(&first),
                                    custom,
                                    date_style,
                                    eff_pos,
                                )
                            }
                            "Logo" => {
                                let mode = if let Some(arc_im) = wm_logo_img {
                                    WatermarkMode::LogoImage(arc_im)
                                } else if let Some(lp) = wm_logo {
                                    WatermarkMode::Logo(lp)
                                } else {
                                    return Ok(make_preview(working, 960));
                                };
                                edit::apply_watermark_img_ex(
                                    working, &mode, wm_opacity, wm_scale, wm_pos, wm_color,
                                    wm_angle, wm_custom_pos,
                                )?
                            }
                            _ => {
                                if wm_backdrop && wm_pos != WatermarkPos::Tiled && wm_angle.abs() < 0.5 {
                                    let [nx, ny] = wm_custom_pos
                                        .map(|(x, y)| [x, y])
                                        .unwrap_or_else(|| watermark_pos_norm(wm_pos));
                                    let px = (working.width().min(working.height()) as f32
                                        * (wm_scale / 100.0))
                                        .max(2.0);
                                    edit::apply_add_text_img(
                                        working, &wm_text, px, wm_color, nx, ny, true, wm_opacity,
                                    )
                                } else {
                                    let mode = WatermarkMode::Text(wm_text);
                                    edit::apply_watermark_img_ex(
                                        working, &mode, wm_opacity, wm_scale, wm_pos, wm_color,
                                        wm_angle, wm_custom_pos,
                                    )?
                                }
                            }
                        },
                        _ => working.clone(),
                    };
                    let mut p = make_preview(&rendered, 960);
                    p.orig_width = orig_w;
                    p.orig_height = orig_h;
                    Ok(p)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (seq, res)
            },
            |(seq, res)| ImageMessage::PreviewLoaded { seq, res },
        )
    }

    fn refresh_compare_diff(&self) -> Task<ImageMessage> {
        let (Some(a), Some(b)) = (self.files.first().cloned(), self.second_file.clone()) else {
            return Task::none();
        };
        let session = self.tool_session_seq;
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    let ia = image_tools::load_image_oriented(&a)?;
                    let ib = image_tools::load_image_oriented(&b)?;
                    Ok(utilities::compare_images_metrics(&ia, &ib))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (session, res)
            },
            |(session, res)| ImageMessage::CompareDiffLoaded { session, res },
        )
    }

    fn crop_aspect_ratio(&self) -> Option<f32> {
        if self.crop_circle {
            return Some(1.0);
        }
        match self.crop_aspect.as_str() {
            "1:1" => Some(1.0),
            "16:9" => Some(16.0 / 9.0),
            "4:3" => Some(4.0 / 3.0),
            "3:2" => Some(3.0 / 2.0),
            "9:16" => Some(9.0 / 16.0),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: ImageMessage) -> Task<ImageMessage> {
        match msg {
            ImageMessage::SearchChanged(s) => {
                self.search = s;
                Task::none()
            }
            ImageMessage::CategorySelected(c) => {
                self.category = c;
                Task::none()
            }
            ImageMessage::OpenTool(id) => {
                let staged = std::mem::take(&mut self.staged_files);
                if id == ToolId::PdfStudio && !staged.is_empty() {
                    if staged.iter().any(|p| file_ext_lower(p) == "pdf") {
                        self.pdf_tool_mode = "Render Pages".into();
                    } else {
                        self.pdf_tool_mode = "Images to PDF".into();
                    }
                }
                if id == ToolId::GifStudio && !staged.is_empty() {
                    if staged.iter().all(|p| file_ext_lower(p) == "gif") {
                        self.gif_studio_mode = "Extract Frames".into();
                    } else if staged
                        .iter()
                        .any(|p| file_matches_tool_mode(ToolId::GifStudio, "Create GIF", &self.pdf_tool_mode, p))
                    {
                        self.gif_studio_mode = "Create GIF".into();
                    }
                }
                // Temporarily keep staged paths alive across reset_for_tool so Hub-pasted clips are never deleted!
                self.staged_files = staged.clone();
                self.reset_for_tool(id);
                self.staged_files.clear();
                if id == ToolId::Crop {
                    if self.orig_size.0 > 0 {
                        if let Some(ratio) = self.crop_aspect_ratio() {
                            self.crop_rect = image_canvas::snap_crop_to_aspect(
                                self.crop_rect,
                                ratio,
                                self.orig_size.0,
                                self.orig_size.1.max(1),
                            );
                        }
                    }
                    self.sync_crop_inputs();
                }
                let mut tasks = Vec::new();
                let mut loaded_from_staged = false;
                if !staged.is_empty() {
                    let matching: Vec<PathBuf> = staged
                        .iter()
                        .filter(|p| file_matches_tool_mode(id, &self.gif_studio_mode, &self.pdf_tool_mode, p))
                        .cloned()
                        .collect();
                    let dropped_temps = staged;
                    let retired = &mut self.retired_pasted_temps;
                    self.pasted_temps.retain(|tp| {
                        if dropped_temps.contains(tp) && !matching.contains(tp) {
                            Self::remove_or_retire_temp(retired, tp.clone());
                            false
                        } else {
                            true
                        }
                    });
                    if !matching.is_empty() {
                        loaded_from_staged = true;
                        tasks.push(self.ingest_files(matching));
                    } else if !dropped_temps.is_empty() {
                        self.error =
                            Some("Staged file type is not supported by this tool.".into());
                    }
                }
                if id == ToolId::TextWatermark && self.cached_wm_logo.is_none() {
                    if let Some(lp) = self.logo_file.clone() {
                        tasks.push(Task::perform(
                            async move {
                                let lp_ret = lp.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    image_tools::load_image_oriented(&lp).map(Arc::new)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (lp_ret, res)
                            },
                            |(path, res)| ImageMessage::WmLogoLoaded { path, res },
                        ));
                    }
                }
                if id == ToolId::Ocr {
                    tasks.push(Task::perform(
                        async {
                            tokio::task::spawn_blocking(ai_ocr::list_windows_ocr_languages)
                                .await
                                .unwrap_or_else(|_| {
                                    vec![("en-US".into(), "English (United States)".into())]
                                })
                        },
                        ImageMessage::OcrLangsLoaded,
                    ));
                }
                if matches!(id, ToolId::RemoveBg | ToolId::Upscale) {
                    let data_dir = self.core.app_data_dir.clone();
                    tasks.push(Task::perform(
                        async move {
                            (
                                ai_ocr::is_rembg_ready(&data_dir),
                                ai_ocr::is_rembg_hq_ready(&data_dir),
                                ai_ocr::is_upscale_ready(&data_dir),
                            )
                        },
                        |(rembg, rembg_hq, upscale)| ImageMessage::AiStatusChecked {
                            rembg,
                            rembg_hq,
                            upscale,
                        },
                    ));
                }
                if (self.files.is_empty() && id == ToolId::QrCode)
                    || (!self.files.is_empty() && !loaded_from_staged)
                {
                    tasks.push(self.run_tool_loaders(id));
                }
                Task::batch(tasks)
            }
            ImageMessage::ClearStagedFiles => {
                self.clear_staged_temps();
                Task::none()
            }
            ImageMessage::SelectPreviewFile(idx) => {
                if self.is_busy() || idx >= self.files.len() || idx == self.active_preview_idx {
                    return Task::none();
                }
                self.active_preview_idx = idx;
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.orig_preview_handle = None;
                self.orig_preview_size = (0, 0);
                self.peek_original = false;
                self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                self.compress_est_latest
                    .store(self.compress_est_seq, Ordering::Release);
                self.compress_est = None;
                self.compress_est_loading = false;
                *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                self.preview_handle = None;
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.error = None;
                self.clear_result_preview();
                self.cached_working = None;
                self.color_full_rgba = None;
                self.exif_rows.clear();
                self.redact_boxes.clear();
                self.crop_rect = [0.05, 0.05, 0.9, 0.9];
                self.crop_circle = false;
                self.zoom_mode = ZoomMode::Fit;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                if let Some(tool) = self.active_tool {
                    return self.run_tool_loaders(tool);
                }
                Task::none()
            }
            ImageMessage::ChainResultToTool { path, tool } => {
                if self.is_busy() {
                    return Task::none();
                }
                let p = PathBuf::from(&path);
                if !p.is_file() {
                    self.missing_paths.insert(path);
                    self.error = Some("Result file no longer exists on disk.".into());
                    return Task::none();
                }
                self.files.clear();
                self.cleanup_pasted_temps();
                self.active_preview_idx = 0;
                if tool == ToolId::Base64 {
                    self.b64_mode = "Encode".into();
                }
                self.staged_files = vec![p];
                self.update(ImageMessage::OpenTool(tool))
            }
            ImageMessage::BackToHub => {
                if self.is_busy() {
                    return Task::none();
                }
                self.cancel_active_work();
                self.cleanup_pasted_temps();
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
                self.orig_preview_handle = None;
                self.orig_preview_size = (0, 0);
                self.peek_original = false;
                self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                self.compress_est_latest
                    .store(self.compress_est_seq, Ordering::Release);
                self.compress_est = None;
                self.compress_est_loading = false;
                *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                self.busy = false;
                self.job_cancel = None;
                self.batch_progress = None;
                self.b64_input.clear();
                self.hover_point = None;
                self.hover_color = None;
                self.active_tool = None;
                self.error = None;
                self.results.clear();
                self.clear_result_preview();
                self.combine_show_preview = false;
                self.release_memory();
                Task::none()
            }

            ImageMessage::PickFiles => {
                if self.is_busy() {
                    return Task::none();
                }
                let tool = self.active_tool.unwrap_or(ToolId::Compress);
                let multi = self.tool_accepts_multiple_current(tool);
                let gif_mode = self.gif_studio_mode.clone();
                let pdf_mode = self.pdf_tool_mode.clone();
                Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new();
                        let dialog = match tool {
                            ToolId::PdfStudio if pdf_mode != "Images to PDF" => {
                                dialog.add_filter("PDF", &["pdf"])
                            }
                            ToolId::PdfStudio => dialog.add_filter(
                                "Images",
                                &[
                                    "png", "jpg", "jpeg", "jfif", "webp", "gif", "bmp", "tiff",
                                    "tif", "ico", "avif", "heic", "heif", "svg", "qoi", "tga",
                                ],
                            ),
                            ToolId::GifStudio if gif_mode == "Extract Frames" => {
                                dialog.add_filter("GIF", &["gif"])
                            }
                            ToolId::GifStudio => dialog.add_filter(
                                "Images / Video",
                                &[
                                    "png", "jpg", "jpeg", "webp", "bmp", "tiff", "tif", "heic",
                                    "heif", "avif", "svg", "mp4", "mov", "mkv", "webm", "avi",
                                    "m4v", "flv", "wmv",
                                ],
                            ),
                            _ => dialog.add_filter(
                                "Images",
                                &[
                                    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif",
                                    "ico", "avif", "heic", "heif", "svg", "qoi", "tga",
                                ],
                            ),
                        };
                        if multi {
                            dialog
                                .pick_files()
                                .await
                                .map(|v| v.into_iter().map(|h| h.path().to_path_buf()).collect())
                                .unwrap_or_default()
                        } else {
                            dialog
                                .pick_file()
                                .await
                                .map(|h| vec![h.path().to_path_buf()])
                                .unwrap_or_default()
                        }
                    },
                    ImageMessage::FilesPicked,
                )
            }
            ImageMessage::PickFirstCompareFile => {
                if self.busy {
                    return Task::none();
                }
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter(
                                "Images",
                                &[
                                    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif",
                                    "ico", "avif", "heic", "heif", "svg", "qoi", "tga",
                                ],
                            )
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    ImageMessage::FirstComparePicked,
                )
            }
            ImageMessage::PickSecondFile => {
                if self.busy {
                    return Task::none();
                }
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter(
                                "Images",
                                &[
                                    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif",
                                    "ico", "avif", "heic", "heif", "svg", "qoi", "tga",
                                ],
                            )
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    ImageMessage::SecondFilePicked,
                )
            }
            ImageMessage::PickLogoFile => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter("Image logo", &["png", "webp", "svg", "jpg", "jpeg"])
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                ImageMessage::LogoFilePicked,
            ),
            ImageMessage::PickQrLogoFile => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter("QR logo", &["png", "webp", "svg", "jpg", "jpeg"])
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                ImageMessage::QrLogoPicked,
            ),
            ImageMessage::ClearQrLogo => {
                self.qr_logo_file = None;
                self.refresh_qr_preview()
            }
            ImageMessage::PasteImage => self.handle_paste_image(),
            ImageMessage::ImagePasted(res) => match res {
                Ok(p) => {
                    if self.is_busy() {
                        Self::remove_or_retire_temp(&mut self.retired_pasted_temps, p);
                        return Task::none();
                    }
                    self.pasted_temps.push(p.clone());
                    if self.active_tool.is_none() {
                        if !self.staged_files.iter().any(|x| x == &p) {
                            self.staged_files.push(p);
                        }
                        self.error = None;
                        return Task::none();
                    }
                    let task = self.ingest_files(vec![p]);
                    let active = self.files.clone();
                    let staged = self.staged_files.clone();
                    let second = self.second_file.clone();
                    let retired = &mut self.retired_pasted_temps;
                    self.pasted_temps.retain(|tp| {
                        if active.contains(tp) || staged.contains(tp) || second.as_ref() == Some(tp)
                        {
                            true
                        } else {
                            Self::remove_or_retire_temp(retired, tp.clone());
                            false
                        }
                    });
                    task
                }
                Err(e) => {
                    self.error = Some(e);
                    Task::none()
                }
            },
            ImageMessage::FilesPicked(paths) => {
                if self.is_busy() {
                    return Task::none();
                }
                self.ingest_files(paths)
            }
            ImageMessage::FirstComparePicked(Some(p)) => {
                if self.busy {
                    return Task::none();
                }
                if !file_matches_tool(ToolId::Compare, &p) {
                    self.error = Some("Selected file type is not supported by this tool".into());
                    return Task::none();
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.error = None;
                self.results.clear();
                self.compare_diff = None;
                self.compare_similarity = None;
                self.compare_psnr = None;
                self.compare_ssim = None;
                self.files = vec![p];
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.run_tool_loaders(ToolId::Compare)
            }
            ImageMessage::FirstComparePicked(None) => Task::none(),
            ImageMessage::SecondFilePicked(Some(p)) => {
                if self.busy {
                    return Task::none();
                }
                if !file_matches_tool(ToolId::Compare, &p) {
                    self.error = Some("Selected file type is not supported by this tool".into());
                    return Task::none();
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.error = None;
                self.results.clear();
                self.compare_diff = None;
                self.compare_similarity = None;
                self.compare_psnr = None;
                self.compare_ssim = None;
                let load_b = self.load_second_preview(p);
                if self.files.is_empty() {
                    load_b
                } else {
                    Task::batch([load_b, self.refresh_compare_diff()])
                }
            }
            ImageMessage::SecondFilePicked(None) => Task::none(),
            ImageMessage::LogoFilePicked(None) => Task::none(),
            ImageMessage::LogoFilePicked(Some(lp)) => {
                self.error = None;
                self.logo_file = Some(lp.clone());
                self.cached_wm_logo = None;
                Task::perform(
                    async move {
                        let lp_ret = lp.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            image_tools::load_image_oriented(&lp).map(Arc::new)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (lp_ret, res)
                    },
                    |(path, res)| ImageMessage::WmLogoLoaded { path, res },
                )
            }
            ImageMessage::QrLogoPicked(None) => Task::none(),
            ImageMessage::QrLogoPicked(Some(lp)) => {
                self.qr_logo_file = Some(lp);
                self.qr_ec = QrEcLevel::H.label().into();
                self.refresh_qr_preview()
            }
            ImageMessage::WmLogoLoaded { path, res } => {
                if self.active_tool == Some(ToolId::TextWatermark)
                    && self.logo_file.as_ref() == Some(&path)
                {
                    match res {
                        Ok(im) => {
                            self.error = None;
                            self.cached_wm_logo = Some((path, im));
                            self.clear_result_preview();
                            return self.refresh_preview();
                        }
                        Err(e) => {
                            self.cached_wm_logo = None;
                            self.error = Some(e);
                            return Task::none();
                        }
                    }
                }
                Task::none()
            }
            ImageMessage::UseResultAsInput(path_str) => {
                if self.is_busy() {
                    return Task::none();
                }
                let p = PathBuf::from(&path_str);
                if !p.is_file() {
                    self.missing_paths.insert(path_str);
                    self.error = Some("Result file no longer exists on disk.".into());
                    return Task::none();
                }
                if let Some(tool) = self.active_tool {
                    if !file_matches_tool_mode(tool, &self.gif_studio_mode, &self.pdf_tool_mode, &p)
                        || tool == ToolId::QrCode
                        || (tool == ToolId::Base64 && self.b64_mode == "Decode")
                    {
                        self.error = Some("This output cannot be fed back into the current tool.".into());
                        return Task::none();
                    }
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.files = vec![p];
                self.active_preview_idx = 0;
                self.cleanup_pasted_temps();
                self.clear_result_preview();
                self.results.clear();
                self.cached_working = None;
                self.color_full_rgba = None;
                self.orig_preview_handle = None;
                self.orig_preview_size = (0, 0);
                self.peek_original = false;
                self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                self.compress_est_latest
                    .store(self.compress_est_seq, Ordering::Release);
                self.compress_est = None;
                self.compress_est_loading = false;
                *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.picked_point = None;
                self.picked_color = None;
                self.hover_point = None;
                self.hover_color = None;
                self.palette.clear();
                self.combine_show_preview = false;
                self.pdf_page_count = None;
                self.compare_diff = None;
                self.compare_similarity = None;
                self.compare_psnr = None;
                self.compare_ssim = None;
                self.exif_rows.clear();
                self.redact_boxes.clear();
                self.ocr_content = text_editor::Content::new();
                self.ocr_actual_lang.clear();
                self.text_output.clear();
                self.error = None;
                self.preview_handle = None;
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.zoom_mode = ZoomMode::Fit;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                let notice = self.show_notice("Loaded result as new input.");
                if let Some(tool) = self.active_tool {
                    return Task::batch([notice, self.run_tool_loaders(tool)]);
                }
                notice
            }
            ImageMessage::CopyImageFile(path_str) => {
                let p = PathBuf::from(&path_str);
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let img = image_tools::load_image_oriented(&p)?;
                            image_tools::write_clipboard_image(&img)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    ImageMessage::CopyImageDone,
                )
            }
            ImageMessage::CopyImageDone(res) => match res {
                Ok(()) => self.show_notice("Image copied to clipboard!"),
                Err(e) => {
                    self.error = Some(e);
                    Task::none()
                }
            },
            ImageMessage::MoveFileUp(idx) => {
                if self.is_busy() {
                    return Task::none();
                }
                if idx > 0 && idx < self.files.len() {
                    self.files.swap(idx, idx - 1);
                    self.combine_show_preview = false;
                    self.preview_handle = None;
                    self.results.clear();
                }
                Task::none()
            }
            ImageMessage::MoveFileDown(idx) => {
                if self.is_busy() {
                    return Task::none();
                }
                if idx + 1 < self.files.len() {
                    self.files.swap(idx, idx + 1);
                    self.combine_show_preview = false;
                    self.preview_handle = None;
                    self.results.clear();
                }
                Task::none()
            }
            ImageMessage::RemoveFile(idx) => {
                if self.is_busy() {
                    return Task::none();
                }
                if idx < self.files.len() {
                    let removed = self.files.remove(idx);
                    if idx < self.active_preview_idx {
                        self.active_preview_idx = self.active_preview_idx.saturating_sub(1);
                    }
                    if let Some(pos) = self.pasted_temps.iter().position(|tp| tp == &removed) {
                        let tp = self.pasted_temps.swap_remove(pos);
                        Self::remove_or_retire_temp(&mut self.retired_pasted_temps, tp);
                    }
                }
                self.combine_show_preview = false;
                if self.active_tool == Some(ToolId::Combine) {
                    self.preview_handle = None;
                    self.results.clear();
                }
                self.clear_result_preview();
                if self.files.is_empty() {
                    self.preview_seq = self.preview_seq.wrapping_add(1);
                    self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                    self.preview_in_flight = false;
                    self.preview_dirty = false;
                    self.orig_preview_handle = None;
                    self.orig_preview_size = (0, 0);
                    self.peek_original = false;
                    self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                    self.compress_est_latest
                        .store(self.compress_est_seq, Ordering::Release);
                    self.compress_est = None;
                    self.compress_est_loading = false;
                    *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                    self.preview_handle = None;
                    self.cached_working = None;
                    self.orig_size = (0, 0);
                    self.preview_size = (0, 0);
                    self.color_full_rgba = None;
                    self.picked_point = None;
                    self.picked_color = None;
                    self.hover_point = None;
                    self.hover_color = None;
                    self.palette.clear();
                    self.compare_a_working = None;
                    self.compare_b_overlay_handle = None;
                    self.compare_diff = None;
                    self.compare_similarity = None;
                    self.compare_psnr = None;
                    self.compare_ssim = None;
                    self.results.clear();
                    self.exif_rows.clear();
                    self.text_output.clear();
                    self.ocr_actual_lang.clear();
                    self.ocr_content = text_editor::Content::new();
                    self.redact_boxes.clear();
                    self.pdf_page_count = None;
                    self.error = None;
                    return Task::none();
                }
                if self.active_preview_idx >= self.files.len() && !self.files.is_empty() {
                    self.active_preview_idx = self.files.len() - 1;
                }
                if matches!(self.active_tool, Some(ToolId::Combine))
                    || (self.active_tool == Some(ToolId::PdfStudio)
                        && self.pdf_tool_mode == "Images to PDF")
                    || (self.active_tool == Some(ToolId::GifStudio)
                        && self.gif_studio_mode != "Extract Frames")
                {
                    return Task::none();
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.orig_preview_handle = None;
                self.orig_preview_size = (0, 0);
                self.peek_original = false;
                self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                self.compress_est_latest
                    .store(self.compress_est_seq, Ordering::Release);
                self.compress_est = None;
                self.compress_est_loading = false;
                *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                self.cached_working = None;
                self.color_full_rgba = None;
                self.exif_rows.clear();
                self.text_output.clear();
                self.ocr_content = text_editor::Content::new();
                self.ocr_actual_lang.clear();
                self.pdf_page_count = None;
                self.error = None;
                self.preview_in_flight = false;
                self.preview_dirty = false;
                if let Some(tool) = self.active_tool {
                    return self.run_tool_loaders(tool);
                }
                self.refresh_preview()
            }
            ImageMessage::ClearFiles => {
                if self.is_busy() {
                    return Task::none();
                }
                self.cleanup_pasted_temps();
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
                self.orig_preview_handle = None;
                self.orig_preview_size = (0, 0);
                self.peek_original = false;
                self.compress_est_seq = self.compress_est_seq.wrapping_add(1);
                self.compress_est_latest
                    .store(self.compress_est_seq, Ordering::Release);
                self.compress_est = None;
                self.compress_est_loading = false;
                *hustfy_lib::state::lock_unpoison(&self.compress_source_cache) = None;
                self.busy = false;
                self.files.clear();
                self.second_file = None;
                self.second_orig_size = (0, 0);
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.picked_point = None;
                self.picked_color = None;
                self.palette.clear();
                self.combine_show_preview = false;
                self.pdf_page_count = None;
                self.exif_rows.clear();
                self.results.clear();
                self.clear_result_preview();
                self.text_output.clear();
                self.ocr_actual_lang.clear();
                self.ocr_content = text_editor::Content::new();
                self.redact_boxes.clear();
                self.zoom_mode = ZoomMode::Fit;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                self.active_preview_idx = 0;
                self.error = None;
                self.release_memory();
                Task::none()
            }

            ImageMessage::SourceLoaded { seq, path, res } => {
                if seq == self.preview_seq {
                    self.preview_in_flight = false;
                    match res {
                        Ok((img, ow, oh)) => {
                            if self.active_tool != Some(ToolId::Compare) {
                                self.error = None;
                            }
                            self.orig_size = (ow, oh);
                            if self.active_tool == Some(ToolId::Crop) {
                                if let Some(ratio) = self.crop_aspect_ratio() {
                                    self.crop_rect = image_canvas::snap_crop_to_aspect(
                                        self.crop_rect,
                                        ratio,
                                        ow.max(1),
                                        oh.max(1),
                                    );
                                }
                            }
                            if self.active_tool == Some(ToolId::Compare) {
                                let pw = img.width();
                                let ph = img.height();
                                let raw = img.to_rgba8().into_raw();
                                self.preview_size = (pw, ph);
                                self.preview_handle =
                                    Some(iced_image::Handle::from_rgba(pw, ph, raw));
                                self.compare_a_working = Some(Arc::clone(&img));
                                self.cached_working = Some((path, img, ow, oh));
                                self.rebuild_compare_buffers();
                                return Task::none();
                            }
                            self.sync_crop_inputs();
                            let orig_pw = img.width();
                            let orig_ph = img.height();
                            let orig_raw = img.to_rgba8().into_raw();
                            self.orig_preview_handle =
                                Some(iced_image::Handle::from_rgba(orig_pw, orig_ph, orig_raw));
                            self.orig_preview_size = (orig_pw, orig_ph);
                            self.cached_working = Some((path, img, ow, oh));
                            let est_task = if self.active_tool == Some(ToolId::Compress) {
                                self.schedule_compress_estimate()
                            } else {
                                Task::none()
                            };
                            return Task::batch([self.refresh_preview(), est_task]);
                        }
                        Err(e) => {
                            self.orig_preview_handle = None;
                            self.orig_preview_size = (0, 0);
                            self.peek_original = false;
                            self.compress_est = None;
                            self.compress_est_loading = false;
                            self.preview_handle = None;
                            self.cached_working = None;
                            self.orig_size = (0, 0);
                            self.preview_size = (0, 0);
                            if self.active_tool == Some(ToolId::Compare) {
                                self.compare_a_working = None;
                                self.compare_b_overlay_handle = None;
                                self.compare_diff = None;
                                self.compare_similarity = None;
                                self.compare_psnr = None;
                                self.compare_ssim = None;
                            }
                            self.error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            ImageMessage::PreviewLoaded { seq, res } => {
                if seq == self.preview_seq {
                    self.preview_in_flight = false;
                    match res {
                        Ok(bmp) => {
                            self.preview_size = (bmp.width, bmp.height);
                            self.orig_size = (bmp.orig_width, bmp.orig_height);
                            self.sync_crop_inputs();
                            self.preview_handle = Some(iced_image::Handle::from_rgba(
                                bmp.width, bmp.height, bmp.rgba,
                            ));
                            #[cfg(debug_assertions)]
                            if let Some((t, true)) = self.qa_pending.clone() {
                                if t == "redact" {
                                    self.qa_pending = None;
                                    self.redact_kind = "Pixelate".into();
                                    self.redact_boxes.push(RedactBox {
                                        x: 0.25,
                                        y: 0.42,
                                        w: 0.35,
                                        h: 0.22,
                                        kind: RedactKind::Pixelate,
                                        strength: 16,
                                    });
                                    return self.refresh_preview();
                                } else if t == "resize" {
                                    self.qa_pending = None;
                                    return self.update(ImageMessage::ResizePreset("1080x1080"));
                                }
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                    if self.preview_dirty {
                        self.preview_dirty = false;
                        return self.refresh_preview();
                    }
                }
                Task::none()
            }
            ImageMessage::PdfPreviewLoaded { seq, res } => {
                if seq == self.preview_seq {
                    self.preview_in_flight = false;
                    match res {
                        Ok((pages, bmp)) => {
                            self.pdf_page_count = Some(pages);
                            self.preview_size = (bmp.width, bmp.height);
                            self.orig_size = (bmp.orig_width, bmp.orig_height);
                            self.preview_handle = Some(iced_image::Handle::from_rgba(
                                bmp.width, bmp.height, bmp.rgba,
                            ));
                        }
                        Err(e) => {
                            let suppress = self.active_tool == Some(ToolId::PdfStudio)
                                && self.pdf_tool_mode == "Extract Embedded"
                                && e.to_ascii_lowercase().contains("pdfium.dll");
                            if !suppress {
                                self.error = Some(e);
                            }
                        }
                    }
                    if self.preview_dirty {
                        self.preview_dirty = false;
                        return self.refresh_preview();
                    }
                }
                Task::none()
            }
            ImageMessage::QrPreviewLoaded { seq, res } => {
                if seq == self.preview_seq {
                    self.preview_in_flight = false;
                    match res {
                        Ok(bmp) => {
                            self.error = None;
                            self.preview_size = (bmp.width, bmp.height);
                            self.orig_size = (bmp.orig_width, bmp.orig_height);
                            self.preview_handle = Some(iced_image::Handle::from_rgba(
                                bmp.width, bmp.height, bmp.rgba,
                            ));
                        }
                        Err(e) => self.error = Some(e),
                    }
                    if self.preview_dirty {
                        self.preview_dirty = false;
                        return self.refresh_qr_preview();
                    }
                }
                Task::none()
            }
            ImageMessage::ResultPreviewLoaded { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                if let Ok(bmp) = res {
                    let handle = iced_image::Handle::from_rgba(bmp.width, bmp.height, bmp.rgba.clone());
                    let tool = self.active_tool;
                    if tool.is_some_and(is_raster_result_tool) && !self.files.is_empty() {
                        // Compute an aspect-safe letterboxed split handle when output aspect differs from input.
                        let (ow, oh) = if self.orig_preview_size.0 > 0 && self.orig_preview_size.1 > 0 {
                            self.orig_preview_size
                        } else {
                            self.preview_size
                        };
                        let split_h = if ow > 0 && oh > 0 && (bmp.width, bmp.height) != (ow, oh) {
                            let ra = ow as f32 / oh as f32;
                            let rb = bmp.width as f32 / bmp.height.max(1) as f32;
                            if (ra - rb).abs() > 0.01 {
                                image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.rgba)
                                    .map(|im| {
                                        let lb = Self::fit_contain_rgba(
                                            &image::DynamicImage::ImageRgba8(im),
                                            ow,
                                            oh,
                                        );
                                        iced_image::Handle::from_rgba(ow, oh, lb)
                                    })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        self.result_preview_handle = Some(handle);
                        self.result_split_handle = split_h;
                        self.result_preview_size = (bmp.width, bmp.height);
                        self.result_orig_size = (bmp.orig_width, bmp.orig_height);
                        self.result_view_mode = "Split".into();
                        self.live_compare = false;
                    } else {
                        self.preview_size = (bmp.width, bmp.height);
                        self.orig_size = (bmp.orig_width, bmp.orig_height);
                        self.preview_handle = Some(handle);
                    }
                }
                Task::none()
            }
            ImageMessage::SecondPreviewLoaded { seq, res } => {
                if seq == self.second_preview_seq {
                    match res {
                        Ok(bmp) => {
                            self.second_orig_size = (bmp.orig_width, bmp.orig_height);
                            if let Some(rgba) =
                                image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.rgba)
                            {
                                self.compare_b_working =
                                    Some(Arc::new(image::DynamicImage::ImageRgba8(rgba)));
                            }
                            self.rebuild_compare_buffers();
                        }
                        Err(e) => {
                            self.second_orig_size = (0, 0);
                            self.compare_b_working = None;
                            self.compare_b_overlay_handle = None;
                            self.compare_diff = None;
                            self.compare_similarity = None;
                            self.compare_psnr = None;
                            self.compare_ssim = None;
                            self.error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            ImageMessage::CompareDiffLoaded { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                match res {
                    Ok(rep) => {
                        self.compare_similarity = Some(rep.similarity_pct);
                        self.compare_psnr = Some(rep.psnr_db);
                        self.compare_ssim = Some(rep.ssim);
                        self.compare_diff = Some((
                            iced_image::Handle::from_rgba(
                                rep.diff_preview.width,
                                rep.diff_preview.height,
                                rep.diff_preview.rgba,
                            ),
                            rep.diff_preview.width,
                            rep.diff_preview.height,
                        ));
                    }
                    Err(e) => {
                        self.compare_diff = None;
                        self.compare_similarity = None;
                        self.compare_psnr = None;
                        self.compare_ssim = None;
                        self.error = Some(e);
                    }
                }
                Task::none()
            }
            ImageMessage::SetZoomFit => {
                self.zoom_mode = ZoomMode::Fit;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                Task::none()
            }
            ImageMessage::SetZoom100 => {
                self.zoom_mode = ZoomMode::Actual100;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                Task::none()
            }
            ImageMessage::SetZoom200 => {
                self.zoom_mode = ZoomMode::Zoom200;
                self.zoom_custom = None;
                self.pan = [0.0, 0.0];
                Task::none()
            }
            ImageMessage::ResultViewModeChanged(m) => {
                if self.result_preview_handle.is_some() {
                    self.result_view_mode = m;
                } else {
                    self.live_compare = m == "Split";
                }
                Task::none()
            }
            ImageMessage::ExitPostResultEdit => {
                self.clear_result_preview();
                self.live_compare = false;
                Task::none()
            }
            ImageMessage::Canvas(ev) => match ev {
                CanvasEvent::CropChanged(r) => {
                    self.crop_rect = r;
                    self.sync_crop_inputs();
                    Task::none()
                }
                CanvasEvent::RedactBoxAdded(r) => {
                    let kind = match self.redact_kind.as_str() {
                        "Pixelate" => RedactKind::Pixelate,
                        "Black Box" => RedactKind::BlackBox,
                        _ => RedactKind::Blur,
                    };
                    self.redact_boxes.push(RedactBox {
                        x: r[0],
                        y: r[1],
                        w: r[2],
                        h: r[3],
                        kind,
                        strength: self.redact_strength,
                    });
                    self.refresh_preview()
                }
                CanvasEvent::RedactTooSmall => {
                    self.show_notice("Drag a larger area to add a redaction box.")
                }
                CanvasEvent::ColorHovered(opt) => {
                    match opt {
                        Some(pt) => {
                            self.hover_point = Some(pt);
                            if let Some(first) = self.active_preview_file() {
                                if let Some((_, full_img)) = self
                                    .color_full_rgba
                                    .as_ref()
                                    .filter(|(p, _)| p == &first)
                                {
                                    self.hover_color = Some(utilities::sample_color_at(
                                        full_img.as_ref(),
                                        pt[0],
                                        pt[1],
                                    ));
                                } else if let Some((_, working, _, _)) = self
                                    .cached_working
                                    .as_ref()
                                    .filter(|(p, _, _, _)| p == &first)
                                {
                                    self.hover_color = Some(utilities::sample_color_at(
                                        working.as_ref(),
                                        pt[0],
                                        pt[1],
                                    ));
                                }
                            }
                        }
                        None => {
                            self.hover_point = None;
                            self.hover_color = None;
                        }
                    }
                    Task::none()
                }
                CanvasEvent::ColorPicked(pt) => {
                    self.picked_point = Some(pt);
                    if let Some(first) = self.active_preview_file() {
                        if let Some((_, full_img)) = self
                            .color_full_rgba
                            .as_ref()
                            .filter(|(p, _)| p == &first)
                        {
                            let sc = utilities::sample_color_at(full_img.as_ref(), pt[0], pt[1]);
                            let hex = sc.hex.clone();
                            self.picked_color = Some(sc);
                            return Task::batch([
                                clipboard::write(hex.clone()),
                                self.show_notice(format!("Copied {}", hex)),
                            ]);
                        }
                        if let Some((_, working, _, _)) = self
                            .cached_working
                            .as_ref()
                            .filter(|(p, _, _, _)| p == &first)
                        {
                            let sc = utilities::sample_color_at(working.as_ref(), pt[0], pt[1]);
                            let hex = sc.hex.clone();
                            self.picked_color = Some(sc);
                            return Task::batch([
                                clipboard::write(hex.clone()),
                                self.show_notice(format!("Copied {}", hex)),
                            ]);
                        }
                        let f = first.clone();
                        let session = self.tool_session_seq;
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    let img = image_tools::load_image_oriented(&f)?;
                                    let c = utilities::sample_color_at(&img, pt[0], pt[1]);
                                    let p = utilities::extract_dominant_palette_ex(&img, 8);
                                    Ok((c, p))
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (session, res)
                            },
                            |(session, res)| ImageMessage::ColorSampled { session, res },
                        );
                    }
                    Task::none()
                }
                CanvasEvent::PointMoved(pt) => match self.active_tool {
                    Some(ToolId::TextWatermark) => {
                        self.wm_custom_pos = Some((pt[0], pt[1]));
                        self.refresh_preview()
                    }
                    _ => Task::none(),
                },
                CanvasEvent::CompareSplitChanged(v) => {
                    if self.result_preview_handle.is_some() || self.live_compare {
                        self.result_split = v.clamp(0.0, 1.0);
                    } else {
                        self.compare_split = v.clamp(0.0, 1.0);
                    }
                    Task::none()
                }
                CanvasEvent::PanSet(p) => {
                    self.pan = p;
                    Task::none()
                }
                CanvasEvent::WheelZoom(dy) => {
                    let cur = self.zoom_factor();
                    let next = if dy > 0.0 {
                        cur * 1.15
                    } else if dy < 0.0 {
                        cur / 1.15
                    } else {
                        cur
                    };
                    if next <= 1.02 {
                        self.zoom_mode = ZoomMode::Fit;
                        self.zoom_custom = None;
                        self.pan = [0.0, 0.0];
                    } else {
                        if next < cur {
                            let r = ((next - 1.0) / (cur - 1.0).max(0.01)).clamp(0.0, 1.0);
                            self.pan = [self.pan[0] * r, self.pan[1] * r];
                        }
                        self.zoom_custom = Some(next.clamp(1.0, 8.0));
                    }
                    Task::none()
                }
            },

            ImageMessage::PeekOriginalStart => {
                self.set_peek_original(true);
                Task::none()
            }
            ImageMessage::PeekOriginalEnd => {
                self.peek_original = false;
                Task::none()
            }
            // Optimize
            ImageMessage::CompressModeChanged(s) => {
                self.compress_mode = s;
                self.schedule_compress_estimate()
            }
            ImageMessage::QualityChanged(v) => {
                self.opt_quality = v;
                self.schedule_compress_estimate()
            }
            ImageMessage::FormatChanged(s) => {
                self.opt_format = s;
                self.schedule_compress_estimate()
            }
            ImageMessage::CompressEstimateReady { seq, res } => {
                if seq == self.compress_est_seq {
                    self.compress_est_loading = false;
                    self.compress_est = res;
                }
                Task::none()
            }
            ImageMessage::TargetKbChanged(s) => {
                self.opt_target_kb = s;
                Task::none()
            }
            ImageMessage::KbFormatChanged(s) => {
                self.kb_format = s;
                Task::none()
            }
            ImageMessage::GifColorsChanged(s) => {
                self.gif_colors = s;
                Task::none()
            }
            ImageMessage::GifScaleChanged(v) => {
                self.gif_scale = v;
                Task::none()
            }
            ImageMessage::ExifLoaded { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                match res {
                    Ok(rows) => self.exif_rows = rows,
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
            ImageMessage::CopyText(s) => {
                self.copied_seq = self.copied_seq.wrapping_add(1);
                let seq = self.copied_seq;
                self.copied_flash = true;
                self.copied_tag = Some(s.clone());
                let note = self.show_notice(format!("Copied: {}", if s.len() > 28 { format!("{}…", s.chars().take(24).collect::<String>()) } else { s.clone() }));
                Task::batch([
                    clipboard::write(s),
                    note,
                    Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            seq
                        },
                        ImageMessage::ClearCopyFlash,
                    ),
                ])
            }
            ImageMessage::ClearCopyFlash(seq) => {
                if seq == self.copied_seq {
                    self.copied_flash = false;
                    self.copied_tag = None;
                }
                Task::none()
            }
            ImageMessage::ClearNotice(seq) => {
                if seq == self.notice_seq {
                    self.notice = None;
                }
                Task::none()
            }

            // Geometry
            ImageMessage::ResizeWChanged(s) => {
                self.resize_w = s;
                self.resize_pct.clear();
                Task::none()
            }
            ImageMessage::ResizeHChanged(s) => {
                self.resize_h = s;
                self.resize_pct.clear();
                Task::none()
            }
            ImageMessage::ResizePctChanged(s) => {
                if !s.trim().is_empty() {
                    self.resize_w.clear();
                    self.resize_h.clear();
                }
                self.resize_pct = s;
                Task::none()
            }
            ImageMessage::ResizePreset(preset) => {
                match preset {
                    "50%" => {
                        self.resize_pct = "50".into();
                        self.resize_w.clear();
                        self.resize_h.clear();
                        self.resize_mode = ResizeMode::Fit.label().into();
                    }
                    "1920x1080" => {
                        self.resize_pct.clear();
                        self.resize_w = "1920".into();
                        self.resize_h = "1080".into();
                        self.resize_mode = ResizeMode::Fill.label().into();
                    }
                    "1280x720" => {
                        self.resize_pct.clear();
                        self.resize_w = "1280".into();
                        self.resize_h = "720".into();
                        self.resize_mode = ResizeMode::Fill.label().into();
                    }
                    "1080x1080" => {
                        self.resize_pct.clear();
                        self.resize_w = "1080".into();
                        self.resize_h = "1080".into();
                        self.resize_mode = ResizeMode::Fill.label().into();
                    }
                    "1080x1920" => {
                        self.resize_pct.clear();
                        self.resize_w = "1080".into();
                        self.resize_h = "1920".into();
                        self.resize_mode = ResizeMode::Fill.label().into();
                    }
                    _ => {}
                }
                Task::none()
            }
            ImageMessage::ResizeModeChanged(s) => {
                self.resize_mode = s;
                Task::none()
            }
            ImageMessage::ResizeNoUpscaleToggled(b) => {
                self.resize_no_upscale = b;
                Task::none()
            }
            ImageMessage::CropAspectChanged(s) => {
                self.crop_aspect = s;
                if let Some(ratio) = self.crop_aspect_ratio() {
                    let (ow, oh) = self.orig_size;
                    self.crop_rect = image_canvas::snap_crop_to_aspect(
                        self.crop_rect,
                        ratio,
                        ow.max(1),
                        oh.max(1),
                    );
                }
                self.sync_crop_inputs();
                self.clear_result_preview();
                Task::none()
            }
            ImageMessage::CropCircleToggled(b) => {
                self.crop_circle = b;
                if b {
                    self.crop_aspect = "1:1".into();
                    let (ow, oh) = self.orig_size;
                    self.crop_rect = image_canvas::snap_crop_to_aspect(
                        self.crop_rect,
                        1.0,
                        ow.max(1),
                        oh.max(1),
                    );
                }
                self.sync_crop_inputs();
                self.clear_result_preview();
                Task::none()
            }
            ImageMessage::CropInputChanged { field, value } => {
                match field {
                    'x' => self.crop_x_str = value.clone(),
                    'y' => self.crop_y_str = value.clone(),
                    'w' => self.crop_w_str = value.clone(),
                    'h' => self.crop_h_str = value.clone(),
                    _ => return Task::none(),
                }
                let Ok(val) = value.trim().parse::<u32>() else {
                    return Task::none();
                };
                let (ow, oh) = self.orig_size;
                if ow == 0 || oh == 0 {
                    return Task::none();
                }
                let iw = ow as f32;
                let ih = oh as f32;
                let min_x = 8.0_f32.min(iw);
                let min_y = 8.0_f32.min(ih);
                let x = (self.crop_rect[0] * iw).clamp(0.0, (iw - min_x).max(0.0));
                let y = (self.crop_rect[1] * ih).clamp(0.0, (ih - min_y).max(0.0));
                let w = (self.crop_rect[2] * iw).clamp(min_x, (iw - x).max(min_x));
                let h = (self.crop_rect[3] * ih).clamp(min_y, (ih - y).max(min_y));
                match field {
                    'x' => {
                        let nx = (val as f32).clamp(0.0, (iw - w).max(0.0));
                        self.crop_rect = [nx / iw, y / ih, (w / iw).min(1.0), (h / ih).min(1.0)];
                    }
                    'y' => {
                        let ny = (val as f32).clamp(0.0, (ih - h).max(0.0));
                        self.crop_rect = [x / iw, ny / ih, (w / iw).min(1.0), (h / ih).min(1.0)];
                    }
                    'w' => {
                        let avail_w = (iw - x).max(min_x);
                        let mut nw = (val as f32).clamp(min_x, avail_w);
                        if let Some(ratio) = self.crop_aspect_ratio() {
                            let avail_h = (ih - y).max(min_y);
                            let mut nh = (nw / ratio).max(min_y);
                            if nh > avail_h {
                                nh = avail_h;
                                nw = (nh * ratio).clamp(min_x, avail_w);
                            }
                            self.crop_h_str = (nh.round() as u32).to_string();
                            self.crop_rect =
                                [x / iw, y / ih, (nw / iw).min(1.0), (nh / ih).min(1.0)];
                        } else {
                            self.crop_rect = [x / iw, y / ih, (nw / iw).min(1.0), (h / ih).min(1.0)];
                        }
                    }
                    'h' => {
                        let avail_h = (ih - y).max(min_y);
                        let mut nh = (val as f32).clamp(min_y, avail_h);
                        if let Some(ratio) = self.crop_aspect_ratio() {
                            let avail_w = (iw - x).max(min_x);
                            let mut nw = (nh * ratio).max(min_x);
                            if nw > avail_w {
                                nw = avail_w;
                                nh = (nw / ratio).clamp(min_y, avail_h);
                            }
                            self.crop_w_str = (nw.round() as u32).to_string();
                            self.crop_rect =
                                [x / iw, y / ih, (nw / iw).min(1.0), (nh / ih).min(1.0)];
                        } else {
                            self.crop_rect = [x / iw, y / ih, (w / iw).min(1.0), (nh / ih).min(1.0)];
                        }
                    }
                    _ => {}
                }
                Task::none()
            }
            ImageMessage::ResetCrop => {
                if let Some(ratio) = self.crop_aspect_ratio() {
                    let (ow, oh) = self.orig_size;
                    self.crop_rect = image_canvas::snap_crop_to_aspect(
                        [0.0, 0.0, 1.0, 1.0],
                        ratio,
                        ow.max(1),
                        oh.max(1),
                    );
                } else {
                    self.crop_rect = [0.0, 0.0, 1.0, 1.0];
                }
                self.sync_crop_inputs();
                Task::none()
            }
            ImageMessage::RotateDegSet(d) => {
                self.rotate_deg = ((d % 360) + 360) % 360;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::FlipHToggled(b) => {
                self.flip_h = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::FlipVToggled(b) => {
                self.flip_v = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::StraightenAngleChanged(v) => {
                self.straighten_angle = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::StraightenAutoCropToggled(b) => {
                self.straighten_auto_crop = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::StraightenBgChanged(s) => {
                self.straighten_bg = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::CombineModeChanged(s) => {
                self.combine_mode = s;
                self.combine_show_preview = false;
                self.preview_handle = None;
                self.results.clear();
                Task::none()
            }
            ImageMessage::CombineColsChanged(s) => {
                self.combine_cols = s;
                self.combine_show_preview = false;
                self.preview_handle = None;
                self.results.clear();
                Task::none()
            }
            ImageMessage::CombineSpacingChanged(s) => {
                self.combine_spacing = s;
                self.combine_show_preview = false;
                self.preview_handle = None;
                self.results.clear();
                Task::none()
            }
            ImageMessage::CombineMatchSizeToggled(b) => {
                self.combine_match_size = b;
                self.combine_show_preview = false;
                self.preview_handle = None;
                self.results.clear();
                Task::none()
            }
            ImageMessage::CombineBgChanged(s) => {
                self.combine_bg = s;
                self.combine_show_preview = false;
                self.preview_handle = None;
                self.results.clear();
                Task::none()
            }

            // Edit
            ImageMessage::WatermarkKindChanged(s) => {
                self.wm_scale = if s == "Logo" {
                    self.wm_scale.clamp(5.0, 60.0)
                } else {
                    self.wm_scale.clamp(2.0, 30.0)
                };
                if s == "Date Stamp" && self.wm_pos == WatermarkPos::Tiled.label() {
                    self.wm_pos = WatermarkPos::BottomRight.label().into();
                    self.wm_custom_pos = None;
                }
                self.wm_kind = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkTextChanged(s) => {
                self.wm_text = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkOpacityChanged(v) => {
                self.wm_opacity = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkScaleChanged(v) => {
                self.wm_scale = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkAngleChanged(v) => {
                self.wm_angle = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkPosChanged(s) => {
                self.wm_pos = s;
                self.wm_custom_pos = None;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WatermarkColorChanged(s) => {
                self.wm_color = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::AddTextBackdropToggled(b) => {
                self.wm_backdrop = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::DateCustomChanged(s) => {
                self.date_custom = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::DateStyleChanged(s) => {
                self.date_style = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BrightnessChanged(v) => {
                self.tone_brightness = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::ContrastChanged(v) => {
                self.tone_contrast = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::SaturationChanged(v) => {
                self.tone_saturation = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::ExposureChanged(v) => {
                self.tone_exposure = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::WarmthChanged(v) => {
                self.tone_warmth = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::SharpenChanged(v) => {
                self.tone_sharpen = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::InvertToggled(b) => {
                self.tone_invert = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::DuotoneChanged(s) => {
                self.tone_duotone = s;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::ResetTone => {
                self.tone_brightness = 0.0;
                self.tone_contrast = 0.0;
                self.tone_saturation = 0.0;
                self.tone_exposure = 0.0;
                self.tone_warmth = 0.0;
                self.tone_sharpen = 0.0;
                self.tone_invert = false;
                self.tone_duotone = "None".into();
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::RedactKindChanged(s) => {
                self.redact_kind = s;
                Task::none()
            }
            ImageMessage::RedactStrengthChanged(v) => {
                self.redact_strength = v;
                Task::none()
            }
            ImageMessage::UndoRedact => {
                self.redact_boxes.pop();
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::ClearRedact => {
                self.redact_boxes.clear();
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BeautifyPadChanged(v) => {
                self.beautify_pad = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BeautifyRadiusChanged(v) => {
                self.beautify_radius = v;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BeautifyShadowToggled(b) => {
                self.beautify_shadow = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BeautifyDotsToggled(b) => {
                self.beautify_dots = b;
                self.clear_result_preview();
                self.refresh_preview()
            }
            ImageMessage::BeautifyBgChanged(s) => {
                self.beautify_bg = s;
                self.clear_result_preview();
                self.refresh_preview()
            }

            // PDF & GIF
            ImageMessage::PdfPageModeChanged(s) => {
                self.pdf_page_mode = s;
                Task::none()
            }
            ImageMessage::PdfMarginChanged(s) => {
                self.pdf_margin = s;
                Task::none()
            }
            ImageMessage::PdfToolModeChanged(s) => {
                if self.is_busy() {
                    return Task::none();
                }
                if s == "Extract Embedded"
                    && self
                        .error
                        .as_deref()
                        .is_some_and(|e| e.to_ascii_lowercase().contains("pdfium.dll"))
                {
                    self.error = None;
                }
                self.pdf_tool_mode = s;
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.pdf_page_count = None;
                self.files.retain(|p| {
                    file_matches_tool_mode(
                        ToolId::PdfStudio,
                        &self.gif_studio_mode,
                        &self.pdf_tool_mode,
                        p,
                    )
                });
                if self.pdf_tool_mode != "Images to PDF" && self.files.len() > 1 {
                    self.files.truncate(1);
                }
                let keep = &self.files;
                let retired = &mut self.retired_pasted_temps;
                self.pasted_temps.retain(|tp| {
                    if keep.contains(tp) {
                        true
                    } else {
                        Self::remove_or_retire_temp(retired, tp.clone());
                        false
                    }
                });
                self.active_preview_idx = 0;
                self.results.clear();
                self.clear_result_preview();
                self.preview_handle = None;
                self.cached_working = None;
                if self.files.is_empty() {
                    Task::none()
                } else {
                    self.run_tool_loaders(ToolId::PdfStudio)
                }
            }
            ImageMessage::PdfPagesSpecChanged(s) => {
                self.pdf_pages_spec = s;
                Task::none()
            }
            ImageMessage::PdfDpiChanged(s) => {
                self.pdf_dpi = s;
                Task::none()
            }
            ImageMessage::PdfZipToggled(b) => {
                self.pdf_zip = b;
                Task::none()
            }
            ImageMessage::GifStudioModeChanged(s) => {
                if self.is_busy() {
                    return Task::none();
                }
                self.gif_studio_mode = s;
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.orig_size = (0, 0);
                self.preview_size = (0, 0);
                self.files.retain(|p| {
                    file_matches_tool_mode(ToolId::GifStudio, &self.gif_studio_mode, &self.pdf_tool_mode, p)
                });
                if self.gif_studio_mode == "Extract Frames" && self.files.len() > 1 {
                    self.files.truncate(1);
                }
                let keep = &self.files;
                let retired = &mut self.retired_pasted_temps;
                self.pasted_temps.retain(|tp| {
                    if keep.contains(tp) {
                        true
                    } else {
                        Self::remove_or_retire_temp(retired, tp.clone());
                        false
                    }
                });
                self.active_preview_idx = 0;
                self.results.clear();
                self.clear_result_preview();
                self.preview_handle = None;
                self.cached_working = None;
                if self.files.is_empty() {
                    return Task::none();
                }
                self.run_tool_loaders(ToolId::GifStudio)
            }
            ImageMessage::GifFpsChanged(v) => {
                self.gif_fps = v;
                Task::none()
            }
            ImageMessage::GifMaxWidthChanged(s) => {
                self.gif_max_w = s;
                Task::none()
            }

            // Utilities
            ImageMessage::QrTextChanged(s) => {
                self.qr_text = s;
                if self.qr_text.trim().is_empty() {
                    self.preview_seq = self.preview_seq.wrapping_add(1);
                    self.preview_handle = None;
                    self.preview_in_flight = false;
                    self.preview_dirty = false;
                    return Task::none();
                }
                self.refresh_qr_preview()
            }
            ImageMessage::QrFgChanged(s) => {
                self.qr_fg = s;
                self.refresh_qr_preview()
            }
            ImageMessage::QrBgChanged(s) => {
                self.qr_bg = s;
                self.refresh_qr_preview()
            }
            ImageMessage::QrSizeChanged(s) => {
                self.qr_size = s;
                Task::none()
            }
            ImageMessage::QrEcChanged(s) => {
                self.qr_ec = s;
                self.refresh_qr_preview()
            }
            ImageMessage::Base64ModeChanged(s) => {
                if self.busy {
                    return Task::none();
                }
                let was_mode = std::mem::replace(&mut self.b64_mode, s);
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.text_output.clear();
                self.results.clear();
                if self.b64_mode == "Decode" && was_mode != "Decode" {
                    self.preview_seq = self.preview_seq.wrapping_add(1);
                    self.preview_handle = None;
                    self.cached_working = None;
                    self.preview_in_flight = false;
                    self.preview_dirty = false;
                } else if self.b64_mode == "Encode" && was_mode != "Encode" {
                    self.preview_seq = self.preview_seq.wrapping_add(1);
                    self.preview_handle = None;
                    self.preview_in_flight = false;
                    self.preview_dirty = false;
                    if let Some(first) = self.files.first().cloned() {
                        let fmt = parse_b64_fmt(&self.b64_fmt);
                        let session = self.tool_session_seq;
                        self.busy = true;
                        let worker_guard = ImageWorkerGuard::new();
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    let _w = worker_guard;
                                    utilities::encode_image_base64(&first, fmt)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (session, res)
                            },
                            |(session, res)| ImageMessage::TextOutputReady { session, res },
                        );
                    } else {
                        self.orig_size = (0, 0);
                        self.preview_size = (0, 0);
                    }
                }
                Task::none()
            }
            ImageMessage::Base64FormatChanged(s) => {
                if self.busy {
                    return Task::none();
                }
                self.b64_fmt = s;
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                if let Some(first) = self.files.first().cloned() {
                    if self.b64_mode == "Encode" {
                        let fmt = parse_b64_fmt(&self.b64_fmt);
                        let session = self.tool_session_seq;
                        self.busy = true;
                        let worker_guard = ImageWorkerGuard::new();
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    let _w = worker_guard;
                                    utilities::encode_image_base64(&first, fmt)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (session, res)
                            },
                            |(session, res)| ImageMessage::TextOutputReady { session, res },
                        );
                    }
                }
                Task::none()
            }
            ImageMessage::Base64InputChanged(s) => {
                self.b64_input = s;
                Task::none()
            }
            ImageMessage::CompareViewChanged(s) => {
                self.compare_view = s;
                if self.compare_view == "Heatmap" && self.compare_diff.is_none() {
                    return self.refresh_compare_diff();
                }
                Task::none()
            }
            ImageMessage::CompareOpacityChanged(v) => {
                self.compare_opacity = v.clamp(0.0, 1.0);
                Task::none()
            }
            ImageMessage::ExportCompare { side_by_side } => {
                let (Some(a), Some(b)) = (self.files.first().cloned(), self.second_file.clone())
                else {
                    self.error = Some("Choose both Image A and Image B first.".into());
                    return Task::none();
                };
                if self.is_busy() {
                    return Task::none();
                }
                let cancel = Arc::new(AtomicBool::new(false));
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.busy = true;
                self.job_cancel = Some(Arc::clone(&cancel));
                self.error = None;
                let session = self.tool_session_seq;
                let out_dir = self.output_dir_for(self.files.first().map(|p| p.as_path()));
                let worker_guard = ImageWorkerGuard::new();
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(
                            move || -> Result<(Vec<ToolResultSummary>, Vec<String>), String> {
                                let _w = worker_guard;
                                image_tools::check_cancel(Some(&cancel))?;
                                let ia = image_tools::load_image_oriented(&a)?;
                                let ib = image_tools::load_image_oriented(&b)?;
                                image_tools::check_cancel(Some(&cancel))?;
                                let p = utilities::export_compare_image(
                                    &ia,
                                    &ib,
                                    &out_dir,
                                    side_by_side,
                                    "png",
                                )?;
                                let title = p
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("compare.png")
                                    .to_string();
                                let detail = format_dims_diff(None, &p);
                                Ok((
                                    vec![ToolResultSummary {
                                        title,
                                        detail,
                                        path: p.to_string_lossy().to_string(),
                                        is_raster: true,
                                    }],
                                    Vec::new(),
                                ))
                            },
                        )
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (session, res)
                    },
                    |(session, res)| ImageMessage::TaskDone { session, res },
                )
            }
            ImageMessage::ColorSampled { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                match res {
                    Ok((c, pal)) => {
                        self.picked_color = Some(c);
                        self.palette = pal;
                    }
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
            ImageMessage::ColorFullLoaded { session, path, res } => {
                if session == self.tool_session_seq {
                    match res {
                        Ok((img, c, pal)) => {
                            let sample = if let Some(pt) = self.picked_point {
                                utilities::sample_color_at(img.as_ref(), pt[0], pt[1])
                            } else {
                                self.picked_point = Some([0.5, 0.5]);
                                c
                            };
                            self.color_full_rgba = Some((path, img));
                            self.picked_color = Some(sample);
                            self.palette = pal;
                            #[cfg(debug_assertions)]
                            if let Some((t, true)) = self.qa_pending.take() {
                                if t == "color" {
                                    if let Some((_, ref fi)) = self.color_full_rgba {
                                        let hp = [0.42, 0.56];
                                        self.hover_point = Some(hp);
                                        self.hover_color = Some(utilities::sample_color_at(fi.as_ref(), hp[0], hp[1]));
                                    }
                                }
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Task::none()
            }
            ImageMessage::PasteBase64 => clipboard::read().map(ImageMessage::Base64Pasted),
            ImageMessage::Base64Pasted(opt) => {
                if let Some(txt) = opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    self.b64_input = txt;
                    Task::none()
                } else {
                    self.show_notice("Clipboard does not contain Base64 text.")
                }
            }

            // AI & OCR
            ImageMessage::OcrLangChanged(choice) => {
                self.ocr_lang = choice;
                Task::none()
            }
            ImageMessage::OcrLangsLoaded(langs) => {
                let mut list = vec![OcrLangChoice {
                    tag: "auto".into(),
                    display: "Auto (System)".into(),
                }];
                for (tag, disp) in langs {
                    if !list.iter().any(|l| l.tag == tag) {
                        list.push(OcrLangChoice {
                            tag: tag.clone(),
                            display: format!("{} ({})", disp, tag),
                        });
                    }
                }
                self.ocr_langs = list;
                Task::none()
            }
            ImageMessage::OcrEditorAction(action) => {
                self.ocr_content.perform(action);
                Task::none()
            }
            ImageMessage::OpenWindowsLangSettings => {
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new("cmd")
                        .creation_flags(image_tools::CREATE_NO_WINDOW)
                        .args(["/c", "start", "", "ms-settings:regionlanguage"])
                        .spawn();
                }
                Task::none()
            }
            ImageMessage::AiStatusChecked {
                rembg,
                rembg_hq,
                upscale,
            } => {
                self.rembg_ready = rembg;
                self.rembg_hq_ready = rembg_hq;
                self.upscale_ready = upscale;
                Task::none()
            }
            ImageMessage::InstallAiModel(which) => {
                if self.is_busy() || self.ai_installing.is_some() {
                    return Task::none();
                }
                self.ai_installing = Some(which.clone());
                self.ai_install_progress = 0.0;
                self.ai_install_stage = "Starting download...".into();
                self.error = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        if which == "Remove Background HQ" {
                            ai_ocr::install_ai_rembg_hq(core).await
                        } else if which == "Repair Remove Background" {
                            ai_ocr::repair_ai_rembg(core).await
                        } else if which == "Remove Background" {
                            ai_ocr::install_ai_rembg(core).await
                        } else {
                            ai_ocr::install_ai_upscale(core).await
                        }
                    },
                    ImageMessage::AiModelInstalled,
                )
            }
            ImageMessage::CancelAiInstall => {
                ai_ocr::cancel_ai_install();
                self.ai_install_stage = "Cancelling...".into();
                Task::none()
            }
            ImageMessage::UninstallAiModel(which) => {
                if self.is_busy() || self.ai_installing.is_some() {
                    return Task::none();
                }
                self.ai_uninstalling = true;
                let data_dir = self.core.app_data_dir.clone();
                let worker_guard = ImageWorkerGuard::new();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let _w = worker_guard;
                            if which == "Upscale AI" {
                                ai_ocr::uninstall_ai_upscale(&data_dir)
                            } else {
                                ai_ocr::uninstall_ai_rembg(&data_dir)
                            }
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    ImageMessage::AiModelsUninstalled,
                )
            }
            ImageMessage::AiModelsUninstalled(res) => {
                self.ai_uninstalling = false;
                self.rembg_ready = ai_ocr::is_rembg_ready(&self.core.app_data_dir);
                self.rembg_hq_ready = ai_ocr::is_rembg_hq_ready(&self.core.app_data_dir);
                self.upscale_ready = ai_ocr::is_upscale_ready(&self.core.app_data_dir);
                match res {
                    Ok(msg) => self.show_notice(msg),
                    Err(e) => {
                        self.error = Some(e);
                        Task::none()
                    }
                }
            }
            ImageMessage::AiModelInstalled(res) => {
                self.ai_installing = None;
                self.ai_install_progress = 0.0;
                self.ai_install_stage.clear();
                self.rembg_ready = ai_ocr::is_rembg_ready(&self.core.app_data_dir);
                self.rembg_hq_ready = ai_ocr::is_rembg_hq_ready(&self.core.app_data_dir);
                self.upscale_ready = ai_ocr::is_upscale_ready(&self.core.app_data_dir);
                match res {
                    Ok(msg) => self.show_notice(msg),
                    Err(e) => {
                        if e != "Cancelled" {
                            self.error = Some(e);
                        }
                        Task::none()
                    }
                }
            }
            ImageMessage::RemoveBgModelChanged(s) => {
                self.rembg_model = s;
                Task::none()
            }
            ImageMessage::RemoveBgSolidToggled(b) => {
                self.rembg_solid = b;
                if !b && self.opt_format == "jpg" {
                    self.opt_format = "png".into();
                }
                self.clear_result_preview();
                Task::none()
            }
            ImageMessage::RemoveBgHexChanged(s) => {
                self.rembg_hex = s;
                Task::none()
            }
            ImageMessage::UpscaleScaleChanged(s) => {
                self.upscale_scale = s;
                Task::none()
            }
            ImageMessage::UpscaleModeChanged(s) => {
                self.upscale_mode = s;
                Task::none()
            }

            ImageMessage::Run => self.run_tool_override(None),
            ImageMessage::CancelWork => {
                self.cancel_active_work();
                self.batch_progress = self
                    .batch_progress
                    .as_ref()
                    .map(|(d, t, _)| (*d, *t, "Cancelling...".into()));
                Task::none()
            }
            ImageMessage::ToggleCombinePreview => {
                self.combine_show_preview = !self.combine_show_preview;
                if self.combine_show_preview && self.preview_handle.is_none() {
                    if let Some(pp) = self
                        .results
                        .first()
                        .map(|r| PathBuf::from(&r.path))
                        .filter(|p| p.is_file() && is_previewable_raster_path(p))
                    {
                        let session = self.tool_session_seq;
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    let img = image_tools::load_image_oriented(&pp)?;
                                    Ok(make_preview(&img, 960))
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (session, res)
                            },
                            |(session, res)| ImageMessage::ResultPreviewLoaded { session, res },
                        );
                    }
                }
                Task::none()
            }
            ImageMessage::TaskDone { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                self.busy = false;
                self.job_cancel = None;
                self.batch_progress = None;
                match res {
                    Ok((items, errs)) => {
                        self.error = (!errs.is_empty()).then(|| errs.join("\n"));
                        if self.active_tool == Some(ToolId::Combine) && !items.is_empty() {
                            self.combine_show_preview = true;
                        }
                        let preview_path = if self.active_tool.is_some_and(is_raster_result_tool)
                            || self.active_tool == Some(ToolId::Combine)
                            || (self.active_tool == Some(ToolId::Base64)
                                && self.b64_mode == "Decode")
                        {
                            items
                                .get(self.active_preview_idx)
                                .or_else(|| items.first())
                                .map(|r| PathBuf::from(&r.path))
                                .filter(|p| is_previewable_raster_path(p))
                        } else {
                            None
                        };
                        for r in &items {
                            self.missing_paths.remove(&r.path);
                        }
                        self.results = items;
                        if let Some(pp) = preview_path {
                            return Task::perform(
                                async move {
                                    let res = tokio::task::spawn_blocking(move || {
                                        let img = image_tools::load_image_oriented(&pp)?;
                                        Ok(make_preview(&img, 960))
                                    })
                                    .await
                                    .unwrap_or_else(|e| Err(e.to_string()));
                                    (session, res)
                                },
                                |(session, res)| ImageMessage::ResultPreviewLoaded { session, res },
                            );
                        }
                    }
                    Err(e) => {
                        if e != "Cancelled" {
                            self.error = Some(e);
                        } else {
                            return self.show_notice("Operation cancelled.");
                        }
                    }
                }
                Task::none()
            }
            ImageMessage::OcrOutputReady { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                self.busy = false;
                self.job_cancel = None;
                match res {
                    Ok((txt, lang_used)) => {
                        self.ocr_actual_lang = lang_used;
                        if txt.trim().is_empty() {
                            self.error = Some("No text detected in this image.".into());
                            self.ocr_content = text_editor::Content::new();
                        } else {
                            self.error = None;
                            self.ocr_content = text_editor::Content::with_text(&txt);
                        }
                    }
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
            ImageMessage::TextOutputReady { session, res } => {
                if session != self.tool_session_seq {
                    return Task::none();
                }
                self.busy = false;
                self.job_cancel = None;
                match res {
                    Ok(txt) => {
                        self.error = None;
                        self.text_output = txt;
                    }
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
            ImageMessage::SaveOcrTxt => {
                let txt = self.ocr_content.text();
                if txt.trim().is_empty() {
                    return Task::none();
                }
                let out_dir = self.output_dir_for(self.files.first().map(|p| p.as_path()));
                let stem = self
                    .files
                    .first()
                    .map(|p| image_tools::source_stem(p))
                    .unwrap_or_else(|| "ocr".into());
                let path = image_tools::image_output_path(&out_dir, &stem, "ocr", "txt");
                if let Err(e) = hustfy_lib::state::write_file_atomic(&path, txt.as_bytes()) {
                    self.error = Some(e);
                } else {
                    self.results = vec![ToolResultSummary {
                        title: path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("ocr.txt")
                            .into(),
                        detail: "Saved UTF-8 text".into(),
                        path: path.to_string_lossy().to_string(),
                        is_raster: false,
                    }];
                }
                Task::none()
            }
            ImageMessage::OpenFile(p) => {
                if !Path::new(&p).is_file() {
                    self.missing_paths.insert(p);
                    return Task::none();
                }
                if let Err(e) = downloader::open_file_default(&p) {
                    self.error = Some(e);
                }
                Task::none()
            }
            ImageMessage::OpenPath(p) => {
                if !Path::new(&p).exists() {
                    self.missing_paths.insert(p);
                    return Task::none();
                }
                if let Err(e) = downloader::open_path_in_explorer(&p) {
                    self.error = Some(e);
                }
                Task::none()
            }
            ImageMessage::DismissError => {
                self.error = None;
                Task::none()
            }
        }
    }

    fn run_tool_override(&mut self, forced: Option<ToolId>) -> Task<ImageMessage> {
        let Some(tool) = forced.or(self.active_tool) else {
            return Task::none();
        };
        if self.is_busy() || matches!(tool, ToolId::ColorPicker | ToolId::Compare) {
            return Task::none();
        }
        if self.ai_installing.is_some() && matches!(tool, ToolId::RemoveBg | ToolId::Upscale) {
            self.error = Some("Wait for the active AI model download to finish first.".into());
            return Task::none();
        }
        let files = self.files.clone();
        let default_out_dir = self.output_dir();
        let out_dir = default_out_dir.clone();
        let data_dir = self.core.app_data_dir.clone();

        if tool != ToolId::QrCode
            && !(tool == ToolId::Base64 && self.b64_mode == "Decode")
            && files.is_empty()
        {
            self.error = Some("Select at least one file first".into());
            return Task::none();
        }

        // Inline numeric validation instead of silently substituting defaults.
        let need_target_kb = tool == ToolId::Compress
            && self.compress_mode == "Target KB"
            && files.iter().any(|f| !matches!(file_ext_lower(f).as_str(), "gif" | "svg"));
        let target_kb = if need_target_kb {
            match parse_checked_u32(&self.opt_target_kb, "Target KB", 5, 50_000) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    self.error = Some("Enter a target size in KB (5–50000).".into());
                    return Task::none();
                }
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            }
        } else {
            200
        };
        let (resize_w, resize_h, resize_pct) = if tool == ToolId::Resize {
            let rw = match parse_checked_u32(&self.resize_w, "Width", 1, 16_384) {
                Ok(v) => v,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            };
            let rh = match parse_checked_u32(&self.resize_h, "Height", 1, 16_384) {
                Ok(v) => v,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            };
            let rp = match parse_checked_f32(&self.resize_pct, "Scale %", 1.0, 1000.0) {
                Ok(v) => v,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            };
            if rw.is_none() && rh.is_none() && rp.is_none() {
                self.error = Some("Enter width, height, or scale percentage.".into());
                return Task::none();
            }
            (rw, rh, rp)
        } else {
            (None, None, None)
        };
        let (combine_cols, combine_spacing) = if tool == ToolId::Combine {
            let cols = match parse_checked_u32(&self.combine_cols, "Grid columns", 1, 12) {
                Ok(Some(v)) => v,
                Ok(None) => 2,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            };
            let sp = match parse_checked_u32(&self.combine_spacing, "Spacing", 0, 200) {
                Ok(Some(v)) => v,
                Ok(None) => 0,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            };
            (cols, sp)
        } else {
            (2, 12)
        };
        let pdf_margin = if tool == ToolId::PdfStudio && self.pdf_tool_mode == "Images to PDF" {
            match parse_checked_f32(&self.pdf_margin, "Margin", 0.0, 96.0) {
                Ok(Some(v)) => v,
                Ok(None) => 0.0,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            }
        } else {
            24.0
        };
        let gif_max_w = if tool == ToolId::GifStudio && self.gif_studio_mode != "Extract Frames" {
            match parse_checked_u32(&self.gif_max_w, "Max width", 120, 1920) {
                Ok(Some(v)) => v,
                Ok(None) => 640,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            }
        } else {
            640
        };
        let qr_size = if tool == ToolId::QrCode {
            match parse_checked_u32(&self.qr_size, "QR size", 128, 2048) {
                Ok(Some(v)) => v,
                Ok(None) => 512,
                Err(e) => {
                    self.error = Some(e);
                    return Task::none();
                }
            }
        } else {
            512
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
        self.busy = true;
        self.job_cancel = Some(Arc::clone(&cancel));
        self.batch_progress = (files.len() > 1).then(|| (0, files.len(), "Starting...".into()));
        self.error = None;
        self.results.clear();
        self.clear_result_preview();
        let session = self.tool_session_seq;

        if tool == ToolId::Ocr {
            let first = files[0].clone();
            let lang = (self.ocr_lang.tag != "auto").then(|| self.ocr_lang.tag.clone());
            let worker_guard = ImageWorkerGuard::new();
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let _w = worker_guard;
                        ai_ocr::run_windows_ocr_ex(&first, lang.as_deref())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::OcrOutputReady { session, res },
            );
        }

        if tool == ToolId::Base64 && self.b64_mode == "Encode" {
            let first = files[0].clone();
            let fmt = parse_b64_fmt(&self.b64_fmt);
            let worker_guard = ImageWorkerGuard::new();
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let _w = worker_guard;
                        utilities::encode_image_base64(&first, fmt)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::TextOutputReady { session, res },
            );
        }

        let events = self.core.events.clone();
        let compress_mode = self.compress_mode.clone();
        let opt_q = self.opt_quality;
        let opt_fmt = self.opt_format.clone();
        let kb_fmt = self.kb_format.clone();
        let gif_colors = self.gif_colors.parse::<u16>().unwrap_or(128);
        let gif_scale = self.gif_scale;

        let resize_mode = parse_resize_mode(&self.resize_mode);
        let resize_no_upscale = self.resize_no_upscale;
        let crop_rect = self.crop_rect;
        let crop_circle = self.crop_circle;
        let rotate_deg = self.rotate_deg;
        let flip_h = self.flip_h;
        let flip_v = self.flip_v;
        let straighten_angle = self.straighten_angle;
        let straighten_crop = self.straighten_auto_crop;
        let straighten_bg = parse_opt_bg_rgb(&self.straighten_bg);
        let combine_layout = match self.combine_mode.as_str() {
            "Vertical" => CombineLayout::Vertical,
            "Grid" => CombineLayout::Grid(combine_cols),
            _ => CombineLayout::Horizontal,
        };
        let combine_match_size = self.combine_match_size;
        let combine_bg = match parse_opt_bg_rgb(&self.combine_bg) {
            Some(rgb) => [rgb[0], rgb[1], rgb[2], 255],
            None => [255, 255, 255, 0],
        };

        let wm_kind = self.wm_kind.clone();
        let wm_text = self.wm_text.clone();
        let wm_logo = self.logo_file.clone();
        let wm_logo_img = wm_logo.as_ref().and_then(|lp| {
            self.cached_wm_logo
                .as_ref()
                .filter(|(p, _)| p == lp)
                .map(|(_, im)| Arc::clone(im))
        });
        let wm_opacity = self.wm_opacity;
        let wm_scale = self.wm_scale;
        let wm_angle = self.wm_angle;
        let wm_pos = parse_pos(&self.wm_pos);
        let wm_custom_pos = self.wm_custom_pos;
        let wm_color = image_tools::parse_hex_color(&self.wm_color, [255, 255, 255]);
        let wm_backdrop = self.wm_backdrop;
        let date_custom = self.date_custom.clone();
        let date_style = if self.date_style == "Clean Minimal" {
            DateStampStyle::CleanMinimal
        } else {
            DateStampStyle::Film90s
        };
        let tone_b = self.tone_brightness;
        let tone_c = self.tone_contrast;
        let tone_s = self.tone_saturation;
        let tone_exp = self.tone_exposure;
        let tone_warm = self.tone_warmth;
        let tone_sharp = self.tone_sharpen;
        let tone_inv = self.tone_invert;
        let tone_duo = duotone_stops(&self.tone_duotone);
        let redact_boxes = self.redact_boxes.clone();
        let beautify_pad = self.beautify_pad;
        let beautify_rad = self.beautify_radius;
        let beautify_shadow = self.beautify_shadow;
        let beautify_dots = self.beautify_dots;
        let beautify_bg = parse_beautify_bg(&self.beautify_bg);

        let pdf_mode = parse_pdf_mode(&self.pdf_page_mode);
        let pdf_tool_mode = self.pdf_tool_mode.clone();
        let pdf_spec = self.pdf_pages_spec.clone();
        let pdf_dpi = self.pdf_dpi.parse::<u32>().unwrap_or(200);
        let pdf_zip = self.pdf_zip;
        let gif_studio_mode = self.gif_studio_mode.clone();
        let gif_fps = self.gif_fps;

        let qr_text = self.qr_text.clone();
        let qr_fg = self.qr_fg.clone();
        let qr_bg = self.qr_bg.clone();
        let qr_ec = parse_qr_ec(&self.qr_ec);
        let qr_logo = self.qr_logo_file.clone();
        let b64_input = if tool == ToolId::Base64 {
            self.b64_input.clone()
        } else {
            String::new()
        };

        let rembg_model = parse_rembg_model(&self.rembg_model);
        let rembg_solid = self.rembg_solid;
        let rembg_hex = self.rembg_hex.clone();
        let (upscale_scale, upscale_mode) = match self.upscale_scale.as_str() {
            "2x (Fast)" => (2u8, UpscaleMode::Fast2x),
            "2x (HQ)" | "2x" => (2u8, parse_upscale_mode(&self.upscale_mode)),
            _ => (4u8, parse_upscale_mode(&self.upscale_mode)),
        };

        let single_ext = if opt_fmt == "original" || opt_fmt.is_empty() {
            "png".to_string()
        } else {
            opt_fmt.clone()
        };

        let worker_guard = ImageWorkerGuard::new();
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(
                    move || -> Result<(Vec<ToolResultSummary>, Vec<String>), String> {
                        let _w = worker_guard;
                        let mut out = Vec::new();
                        let mut errs = Vec::new();
                        let total = files.len();
                        let emit_prog = |done: usize, f: &Path| {
                            if total > 1 {
                                let current = f
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("file")
                                    .to_string();
                                let _ = events.send(CoreEvent::ImageBatchProgress {
                                    session,
                                    done,
                                    total,
                                    current,
                                });
                            }
                        };
                        let push_path = |out: &mut Vec<ToolResultSummary>,
                                         p: PathBuf,
                                         detail: String| {
                            let title = p
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("output")
                                .to_string();
                            let is_raster = is_previewable_raster_path(&p);
                            out.push(ToolResultSummary {
                                title,
                                detail,
                                path: p.to_string_lossy().to_string(),
                                is_raster,
                            });
                        };
                        let record_err = |errs: &mut Vec<String>, f: &PathBuf, e: String| {
                            let fname = f
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file");
                            errs.push(format!("{}: {}", fname, e));
                        };

                        let file_out_dir = |_f: &Path| -> PathBuf { default_out_dir.clone() };

                        match tool {
                            ToolId::Compress => {
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    let ext = file_ext_lower(f);
                                    if ext == "svg" {
                                        match optimize::compress_svg(f, &dst_dir) {
                                            Ok(r) => {
                                                let pct = r.saved_percent().max(0.0);
                                                push_path(
                                                    &mut out,
                                                    r.output_path,
                                                    format!(
                                                        "{} → {} (-{:.0}%)",
                                                        fmt_bytes(r.original_bytes),
                                                        fmt_bytes(r.output_bytes),
                                                        pct
                                                    ),
                                                );
                                            }
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                    } else if ext == "gif" {
                                        match optimize::compress_gif(f, &dst_dir, gif_colors, gif_scale) {
                                            Ok(r) => push_path(
                                                &mut out,
                                                r.output_path,
                                                format!(
                                                    "{} → {} · {}",
                                                    fmt_bytes(r.original_bytes),
                                                    fmt_bytes(r.output_bytes),
                                                    r.detail
                                                ),
                                            ),
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                    } else if compress_mode == "Target KB" {
                                        match optimize::reduce_image_to_kb(f, &dst_dir, target_kb, &kb_fmt) {
                                            Ok(r) => push_path(
                                                &mut out,
                                                r.output_path,
                                                format!(
                                                    "{} → {} · {}",
                                                    fmt_bytes(r.original_bytes),
                                                    fmt_bytes(r.output_bytes),
                                                    r.detail
                                                ),
                                            ),
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                    } else {
                                        match optimize::compress_image(f, &dst_dir, Some(&opt_fmt), opt_q) {
                                            Ok(r) => {
                                                let detail = format!(
                                                    "{} · {}",
                                                    format_dims_diff(Some(f), &r.output_path),
                                                    r.detail
                                                );
                                                push_path(&mut out, r.output_path, detail);
                                            }
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::ExifMetadata => {
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    match optimize::strip_exif_metadata(f, &dst_dir) {
                                        Ok(p) => {
                                            let d = format_dims_diff(Some(f), &p);
                                            push_path(
                                                &mut out,
                                                p,
                                                format!("Metadata stripped · {}", d),
                                            );
                                        }
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::Resize => {
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    match geometry::resize_image_ex(
                                        f,
                                        &dst_dir,
                                        resize_w,
                                        resize_h,
                                        resize_mode,
                                        resize_pct,
                                        resize_no_upscale,
                                        Some(&opt_fmt),
                                        Some(&cancel),
                                    ) {
                                        Ok(p) => {
                                            let d = format_dims_diff(Some(f), &p);
                                            push_path(&mut out, p, d);
                                        }
                                        Err(e) => {
                                            if e == "Cancelled" {
                                                return Err(e);
                                            }
                                            record_err(&mut errs, f, e);
                                        }
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::Crop => {
                                let p = geometry::crop_image(
                                    &files[0],
                                    &out_dir,
                                    crop_rect[0],
                                    crop_rect[1],
                                    crop_rect[2],
                                    crop_rect[3],
                                    crop_circle,
                                    &single_ext,
                                )?;
                                let d = format_dims_diff(Some(&files[0]), &p);
                                push_path(
                                    &mut out,
                                    p,
                                    if crop_circle {
                                        format!("Circle PNG · {}", d)
                                    } else {
                                        d
                                    },
                                );
                            }
                            ToolId::RotateStraighten => {
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    let res = if straighten_angle.abs() < 0.05 {
                                        geometry::rotate_flip_image(
                                            f,
                                            &dst_dir,
                                            rotate_deg,
                                            flip_h,
                                            flip_v,
                                            Some(&opt_fmt),
                                        )
                                        .map(|p| {
                                            let d = format_dims_diff(Some(f), &p);
                                            (p, d)
                                        })
                                    } else {
                                        let ext_eff = if opt_fmt == "original" || opt_fmt.is_empty() {
                                            let se = file_ext_lower(f);
                                            match se.as_str() {
                                                "jpg" | "jpeg" => "jpg".into(),
                                                "webp" => "webp".into(),
                                                "bmp" => "bmp".into(),
                                                "tiff" | "tif" => "tiff".into(),
                                                _ => "png".into(),
                                            }
                                        } else {
                                            opt_fmt.clone()
                                        };
                                        image_tools::load_image_oriented(f).and_then(|mut im| {
                                            im = match ((rotate_deg % 360) + 360) % 360 {
                                                90 => im.rotate90(),
                                                180 => im.rotate180(),
                                                270 => im.rotate270(),
                                                _ => im,
                                            };
                                            if flip_h {
                                                im = im.fliph();
                                            }
                                            if flip_v {
                                                im = im.flipv();
                                            }
                                            if !straighten_crop {
                                                let rad = straighten_angle.clamp(-45.0, 45.0).to_radians();
                                                let rw = (im.width() as f32 * rad.cos().abs()
                                                    + im.height() as f32 * rad.sin().abs())
                                                    .round()
                                                    .max(1.0) as u32;
                                                let rh = (im.width() as f32 * rad.sin().abs()
                                                    + im.height() as f32 * rad.cos().abs())
                                                    .round()
                                                    .max(1.0) as u32;
                                                image_tools::check_canvas_budget(rw, rh)?;
                                            }
                                            let out_im = geometry::apply_straighten_img_bg(
                                                &im,
                                                straighten_angle,
                                                straighten_crop,
                                                straighten_bg,
                                            );
                                            let p = image_tools::image_output_path(
                                                &dst_dir,
                                                &image_tools::source_stem(f),
                                                "straight",
                                                &ext_eff,
                                            );
                                            image_tools::save_image_hq(&out_im, &p, &ext_eff, 95)?;
                                            let d = format_dims_diff(Some(f), &p);
                                            Ok((p, format!("{:.1}° · {}", straighten_angle, d)))
                                        })
                                    };
                                    match res {
                                        Ok((p, d)) => push_path(&mut out, p, d),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::Combine => {
                                let p = geometry::combine_images_ex(
                                    &files,
                                    &out_dir,
                                    combine_layout,
                                    combine_spacing,
                                    combine_bg,
                                    combine_match_size,
                                    &single_ext,
                                    Some(&cancel),
                                )?;
                                let d = format_dims_diff(None, &p);
                                push_path(
                                    &mut out,
                                    p,
                                    format!("{} images · {}", files.len(), d),
                                );
                            }
                            ToolId::TextWatermark => {
                                if wm_kind == "Date Stamp" {
                                    let custom = (!date_custom.trim().is_empty())
                                        .then_some(date_custom.as_str());
                                    let eff_pos = if wm_pos == WatermarkPos::Tiled {
                                        WatermarkPos::BottomRight
                                    } else {
                                        wm_pos
                                    };
                                    for (i, f) in files.iter().enumerate() {
                                        image_tools::check_cancel(Some(&cancel))?;
                                        emit_prog(i, f);
                                        let dst_dir = file_out_dir(f);
                                        match edit::add_date_stamp(
                                            f, &dst_dir, custom, date_style, eff_pos, &opt_fmt,
                                        ) {
                                            Ok(p) => {
                                                let d = format_dims_diff(Some(f), &p);
                                                push_path(&mut out, p, format!("Date stamped · {}", d));
                                            }
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                        emit_prog(i + 1, f);
                                    }
                                } else if wm_kind == "Text"
                                    && wm_backdrop
                                    && wm_pos != WatermarkPos::Tiled
                                    && wm_angle.abs() < 0.5
                                {
                                    if wm_text.trim().is_empty() {
                                        return Err("Enter text first".into());
                                    }
                                    let [nx, ny] = wm_custom_pos
                                        .map(|(x, y)| [x, y])
                                        .unwrap_or_else(|| watermark_pos_norm(wm_pos));
                                    for (i, f) in files.iter().enumerate() {
                                        image_tools::check_cancel(Some(&cancel))?;
                                        emit_prog(i, f);
                                        let dst_dir = file_out_dir(f);
                                        let ext_eff = if opt_fmt == "original" || opt_fmt.is_empty() {
                                            f.extension()
                                                .and_then(|s| s.to_str())
                                                .map(|s| s.to_ascii_lowercase())
                                                .filter(|e| {
                                                    matches!(
                                                        e.as_str(),
                                                        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "tif"
                                                    )
                                                })
                                                .unwrap_or_else(|| "png".into())
                                        } else {
                                            opt_fmt.clone()
                                        };
                                        let res = image_tools::load_image_oriented(f).and_then(|im| {
                                            let px = (im.width().min(im.height()) as f32
                                                * (wm_scale / 100.0))
                                                .max(2.0);
                                            let out_im = edit::apply_add_text_img(
                                                &im, &wm_text, px, wm_color, nx, ny, true, wm_opacity,
                                            );
                                            let p = image_tools::image_output_path(
                                                &dst_dir,
                                                &image_tools::source_stem(f),
                                                "text",
                                                &ext_eff,
                                            );
                                            image_tools::save_image_hq(&out_im, &p, &ext_eff, 95)?;
                                            Ok(p)
                                        });
                                        match res {
                                            Ok(p) => {
                                                let d = format_dims_diff(Some(f), &p);
                                                push_path(&mut out, p, format!("Text added · {}", d));
                                            }
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                        emit_prog(i + 1, f);
                                    }
                                } else {
                                    let mode = if wm_kind == "Logo" {
                                        if let Some(arc_im) = wm_logo_img {
                                            WatermarkMode::LogoImage(arc_im)
                                        } else {
                                            let lp = wm_logo
                                                .ok_or_else(|| "Choose a logo image first".to_string())?;
                                            let loaded = image_tools::load_image_oriented(&lp)?;
                                            WatermarkMode::LogoImage(Arc::new(loaded))
                                        }
                                    } else {
                                        if wm_text.trim().is_empty() {
                                            return Err("Enter watermark text first".into());
                                        }
                                        WatermarkMode::Text(wm_text)
                                    };
                                    for (i, f) in files.iter().enumerate() {
                                        image_tools::check_cancel(Some(&cancel))?;
                                        emit_prog(i, f);
                                        let dst_dir = file_out_dir(f);
                                        match edit::watermark_image_ex(
                                            f,
                                            &dst_dir,
                                            &mode,
                                            wm_opacity,
                                            wm_scale,
                                            wm_pos,
                                            wm_color,
                                            wm_angle,
                                            wm_custom_pos,
                                            &opt_fmt,
                                        ) {
                                            Ok(p) => {
                                                let d = format_dims_diff(Some(f), &p);
                                                push_path(&mut out, p, format!("Watermarked · {}", d));
                                            }
                                            Err(e) => record_err(&mut errs, f, e),
                                        }
                                        emit_prog(i + 1, f);
                                    }
                                }
                            }
                            ToolId::ContrastDuotone => {
                                let p = edit::adjust_contrast_duotone_ex(
                                    &files[0], &out_dir, tone_b, tone_c, tone_s, tone_exp,
                                    tone_warm, tone_sharp, tone_inv, tone_duo, &single_ext,
                                )?;
                                let d = format_dims_diff(Some(&files[0]), &p);
                                push_path(&mut out, p, d);
                            }
                            ToolId::BlurRedact => {
                                if redact_boxes.is_empty() {
                                    return Err(
                                        "Drag on the image to draw at least one region first"
                                            .into(),
                                    );
                                }
                                let p = edit::apply_redactions(
                                    &files[0], &out_dir, &redact_boxes, &single_ext,
                                )?;
                                let d = format_dims_diff(Some(&files[0]), &p);
                                push_path(
                                    &mut out,
                                    p,
                                    format!("{} region(s) · {}", redact_boxes.len(), d),
                                );
                            }
                            ToolId::ScreenshotBeautifier => {
                                let p = edit::beautify_screenshot(
                                    &files[0], &out_dir, beautify_pad, beautify_rad,
                                    beautify_shadow, beautify_dots, beautify_bg, &single_ext,
                                )?;
                                let d = format_dims_diff(Some(&files[0]), &p);
                                push_path(&mut out, p, d);
                            }
                            ToolId::PdfStudio => {
                                if pdf_tool_mode == "Images to PDF" {
                                    let p = pdf_gif::images_to_pdf_cancel(
                                        &files,
                                        &out_dir,
                                        pdf_mode,
                                        pdf_margin,
                                        Some(&cancel),
                                    )?;
                                    let sz = std::fs::metadata(&p).map(|m| fmt_bytes(m.len())).unwrap_or_default();
                                    push_path(
                                        &mut out,
                                        p,
                                        format!("{} page(s) PDF · {}", files.len(), sz),
                                    );
                                } else if pdf_tool_mode == "Extract Embedded" {
                                    let p = pdf_gif::extract_images_from_pdf_cancel(
                                        &files[0], &out_dir, Some(&cancel),
                                    )?;
                                    let sz = std::fs::metadata(&p).map(|m| fmt_bytes(m.len())).unwrap_or_default();
                                    push_path(&mut out, p, format!("Extracted PDF images · {}", sz));
                                } else {
                                    let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                                    let paths = pdf_gif::pdf_to_images_cancel(
                                        &files[0], &out_dir, &pdf_spec, pdf_dpi, ext, pdf_zip,
                                        Some(&cancel),
                                    )?;
                                    for p in paths {
                                        let d = format_dims_diff(None, &p);
                                        push_path(&mut out, p, format!("{} DPI · {}", pdf_dpi, d));
                                    }
                                }
                            }
                            ToolId::GifStudio => {
                                if gif_studio_mode == "Extract Frames" {
                                    let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                                    let p = pdf_gif::extract_gif_frames_cancel(
                                        &files[0], &out_dir, ext, Some(&cancel),
                                    )?;
                                    let sz = std::fs::metadata(&p).map(|m| fmt_bytes(m.len())).unwrap_or_default();
                                    push_path(&mut out, p, format!("Extracted GIF frames · {}", sz));
                                } else {
                                    let p = pdf_gif::make_gif_cancel(
                                        &files, &out_dir, gif_fps, gif_max_w, Some(&cancel),
                                    )?;
                                    let d = format_dims_diff(None, &p);
                                    push_path(&mut out, p, format!("{} fps · {}", gif_fps, d));
                                }
                            }
                            ToolId::QrCode => {
                                let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                                let (p, _bmp) = utilities::generate_qr_code_ex(
                                    &qr_text,
                                    &out_dir,
                                    &qr_fg,
                                    &qr_bg,
                                    qr_size,
                                    ext,
                                    qr_ec,
                                    qr_logo.as_deref(),
                                )?;
                                push_path(&mut out, p, format!("QR code {}", ext.to_uppercase()));
                            }
                            ToolId::Base64 => {
                                let p = utilities::decode_base64_to_image(&b64_input, &out_dir)?;
                                let d = format_dims_diff(None, &p);
                                push_path(&mut out, p, format!("Decoded Base64 · {}", d));
                            }
                            ToolId::RemoveBg => {
                                let bg = rembg_solid.then(|| {
                                    image_tools::parse_hex_color(&rembg_hex, [255, 255, 255])
                                });
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    match ai_ocr::remove_background_ai_ex(
                                        &data_dir,
                                        f,
                                        &dst_dir,
                                        bg,
                                        &single_ext,
                                        rembg_model,
                                        Some(&cancel),
                                    ) {
                                        Ok(p) => {
                                            let d = format_dims_diff(Some(f), &p);
                                            push_path(&mut out, p, format!("Cutout · {}", d));
                                        }
                                        Err(e) => {
                                            if e == "Cancelled" {
                                                return Err(e);
                                            }
                                            record_err(&mut errs, f, e);
                                        }
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::Upscale => {
                                for (i, f) in files.iter().enumerate() {
                                    image_tools::check_cancel(Some(&cancel))?;
                                    emit_prog(i, f);
                                    let dst_dir = file_out_dir(f);
                                    match ai_ocr::upscale_image_ai_ex(
                                        &data_dir,
                                        f,
                                        &dst_dir,
                                        upscale_scale,
                                        upscale_mode,
                                        &single_ext,
                                        Some(&cancel),
                                    ) {
                                        Ok(p) => {
                                            let d = format_dims_diff(Some(f), &p);
                                            push_path(
                                                &mut out,
                                                p,
                                                format!("{} · {}", upscale_mode.label(), d),
                                            );
                                        }
                                        Err(e) => {
                                            if e == "Cancelled" {
                                                return Err(e);
                                            }
                                            record_err(&mut errs, f, e);
                                        }
                                    }
                                    emit_prog(i + 1, f);
                                }
                            }
                            ToolId::ColorPicker | ToolId::Compare | ToolId::Ocr => {}
                        }
                        Ok((out, errs))
                    },
                )
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (session, res)
            },
            |(session, res)| ImageMessage::TaskDone { session, res },
        )
    }

    pub fn view(
        &self,
        p: theme::Palette,
        dark: bool,
        content_width: f32,
        drag_hover: bool,
        lang: Lang,
    ) -> Element<'_, ImageMessage> {
        match self.active_tool {
            None => self.view_hub(p, content_width, lang),
            Some(id) => self.view_tool(id, p, dark, drag_hover, lang),
        }
    }

    fn view_hub(&self, p: theme::Palette, content_width: f32, lang: Lang) -> Element<'_, ImageMessage> {
        let search_bar = row![
            icons::search(14.0, p.muted),
            text_input(
                lang.pick("Search image tools...", "Tìm công cụ ảnh..."),
                &self.search,
            )
                .id(Self::search_input_id())
                .on_input(ImageMessage::SearchChanged)
                .padding(Padding::from([8, 6]))
                .size(13.0)
                .width(Length::Fill)
                .style(theme::input_style(p)),
            button(text(lang.pick("Paste Image", "Dán ảnh")).size(11.5))
                .on_press(ImageMessage::PasteImage)
                .padding(Padding::from([7, 11]))
                .style(theme::secondary_btn_style(p)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut pills = row![].spacing(6).align_y(Alignment::Center);
        for &cat in ToolCategory::ALL {
            pills = pills.push(
                button(text(lang.category_label(cat)).size(11.5))
                    .on_press(ImageMessage::CategorySelected(cat))
                    .padding(Padding::from([5, 11]))
                    .style(theme::filter_btn_style(p, self.category == cat)),
            );
        }

        let needle = self.search.trim().to_lowercase();
        let filtered: Vec<_> = all_tools()
            .iter()
            .filter(|m| {
                (self.category == ToolCategory::All || m.category == self.category)
                    && (needle.is_empty()
                        || m.title.to_lowercase().contains(&needle)
                        || m.subtitle.to_lowercase().contains(&needle)
                        || short_tile_title(m.id).to_lowercase().contains(&needle)
                        || Lang::Vi.tool_title(m.id).to_lowercase().contains(&needle)
                        || Lang::Vi.tool_subtitle(m.id).to_lowercase().contains(&needle)
                        || m.badge
                            .is_some_and(|b| b.to_lowercase().contains(&needle)))
            })
            .copied()
            .collect();

        let gap = 12.0_f32;
        let cols = if content_width >= 600.0 {
            5usize
        } else if content_width >= 470.0 {
            4usize
        } else {
            3usize
        };
        let tile_side = ((content_width - gap * (cols - 1) as f32) / cols as f32)
            .floor()
            .clamp(108.0, 144.0);
        let icon_box_sz = (tile_side * 0.36).round().clamp(36.0, 56.0);
        let icon_sz = (icon_box_sz * 0.48).round().clamp(18.0, 28.0);
        let label_sz = if tile_side < 116.0 { 11.0 } else { 12.0 };

        let mut grid = Column::new().spacing(gap).width(Length::Fill);
        if filtered.is_empty() {
            grid = grid.push(
                container(text(lang.pick("No matching tools.", "Không tìm thấy công cụ.")).size(13.0).color(p.muted))
                    .padding(32)
                    .width(Length::Fill)
                    .center_x(Length::Fill),
            );
        } else {
            for chunk in filtered.chunks(cols) {
                let mut r = row![].spacing(gap).width(Length::Fill);
                for meta in chunk {
                    let tile_label = if lang == Lang::Vi {
                        lang.tool_title(meta.id)
                    } else {
                        short_tile_title(meta.id)
                    };
                    let icon_box = container(icons::tool_icon(meta.id, icon_sz, p.text))
                        .width(icon_box_sz)
                        .height(icon_box_sz)
                        .center_x(icon_box_sz)
                        .center_y(icon_box_sz)
                        .style(theme::tile_icon_box_style(p));
                    let inner = container(
                        column![
                            icon_box,
                            text(tile_label).size(label_sz).color(p.text).center(),
                        ]
                        .spacing(8)
                        .align_x(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill);
                    let tile = button(inner)
                        .on_press(ImageMessage::OpenTool(meta.id))
                        .padding(10)
                        .width(Length::Fill)
                        .height(tile_side)
                        .style(theme::tile_btn_style(p));
                    let tile_wrapped = tooltip(
                        tile,
                        text(lang.tool_subtitle(meta.id)).size(11.5).color(p.text),
                        tooltip::Position::Bottom,
                    )
                    .gap(6.0)
                    .padding(6.0)
                    .delay(Duration::from_millis(350))
                    .style(theme::card_style(p));
                    r = r.push(container(tile_wrapped).width(Length::FillPortion(1)));
                }
                for _ in chunk.len()..cols {
                    r = r.push(space::horizontal().width(Length::FillPortion(1)));
                }
                grid = grid.push(r);
            }
        }

        let mut root = Column::new().spacing(12).width(Length::Fill).height(Length::Fill);
        root = root.push(search_bar);
        if !self.staged_files.is_empty() {
            let n = self.staged_files.len();
            let msg = if lang == Lang::Vi {
                format!("{} tệp đã sẵn sàng — chọn công cụ bên dưới", n)
            } else {
                format!("{} file{} ready — pick a tool below", n, if n == 1 { "" } else { "s" })
            };
            root = root.push(
                container(
                    row![
                        icons::upload(14.0, p.success),
                        text(msg).size(12.0).color(p.text).width(Length::Fill),
                        button(text(lang.pick("Clear", "Xóa")).size(11.0))
                            .on_press(ImageMessage::ClearStagedFiles)
                            .padding(Padding::from([4, 9]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([8, 12]))
                .width(Length::Fill)
                .style(theme::card_style(p)),
            );
        }
        if let Some(err) = &self.error {
            let friendly = hustfy_lib::i18n::friendly_error(lang, err);
            root = root.push(
                container(
                    row![
                        icons::alert(14.0, p.error_fg),
                        text(friendly).size(11.5).color(p.error_fg).width(Length::Fill),
                        button(icons::close(11.0, p.error_fg))
                            .on_press(ImageMessage::DismissError)
                            .padding(Padding::from([2, 4]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([8, 12]))
                .width(Length::Fill)
                .style(theme::error_box_style(p)),
            );
        }
        root = root
            .push(pills.wrap().vertical_spacing(6))
            .push(
                scrollable(grid)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            );
        root.into()
    }

    fn view_tool(
        &self,
        id: ToolId,
        p: theme::Palette,
        dark: bool,
        drag_hover: bool,
        lang: Lang,
    ) -> Element<'_, ImageMessage> {
        let _meta = tool_meta(id);
        let back_btn = button(
            row![
                icons::arrow_left(13.0, p.text),
                text(lang.pick("Image", "Ảnh")).size(12.0),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .on_press_maybe((!self.is_busy()).then_some(ImageMessage::BackToHub))
        .padding(Padding::from([6, 10]))
        .style(theme::secondary_btn_style(p));

        let mut top = row![
            back_btn,
            column![
                text(lang.tool_title(id)).size(14.5).color(p.text),
                text(lang.tool_subtitle(id)).size(11.0).color(p.muted),
            ]
            .spacing(1)
            .width(Length::Fill),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        if id != ToolId::QrCode
            && id != ToolId::Compare
            && !(id == ToolId::Base64 && self.b64_mode == "Decode")
        {
            if !self.files.is_empty() {
                top = top.push(
                    button(text(lang.pick("Clear", "Xóa")).size(11.5))
                        .on_press_maybe((!self.is_busy()).then_some(ImageMessage::ClearFiles))
                        .padding(Padding::from([6, 10]))
                        .style(theme::ghost_btn_style(p)),
                );
            }
            if !(id == ToolId::PdfStudio && self.pdf_tool_mode != "Images to PDF")
                && !(id == ToolId::GifStudio && self.gif_studio_mode == "Extract Frames")
            {
                top = top.push(
                    button(text(lang.pick("Paste", "Dán")).size(11.5))
                        .on_press_maybe((!self.is_busy()).then_some(ImageMessage::PasteImage))
                        .padding(Padding::from([6, 10]))
                        .style(theme::secondary_btn_style(p)),
                );
            }
            top = top.push(
                button(
                    text(if self.tool_accepts_multiple_current(id) {
                        lang.pick("Add Files", "Thêm tệp")
                    } else {
                        lang.pick("Choose File", "Chọn tệp")
                    })
                    .size(12.0),
                )
                .on_press_maybe((!self.is_busy()).then_some(ImageMessage::PickFiles))
                .padding(Padding::from([6, 12]))
                .style(theme::secondary_btn_style(p)),
            );
        }

        let mut body = Column::new().spacing(10).width(Length::Fill).height(Length::Fill);
        body = body.push(top);

        if let Some(note) = &self.notice {
            body = body.push(
                container(text(note.as_str()).size(11.5).color(p.success))
                    .padding(Padding::from([6, 12]))
                    .width(Length::Fill)
                    .style(theme::card_style(p)),
            );
        }
        if let Some(err) = &self.error {
            let friendly = hustfy_lib::i18n::friendly_error(lang, err);
            body = body.push(
                container(
                    row![
                        icons::alert(14.0, p.error_fg),
                        text(friendly).size(11.5).color(p.error_fg).width(Length::Fill),
                        button(icons::close(11.0, p.error_fg))
                            .on_press(ImageMessage::DismissError)
                            .padding(Padding::from([2, 4]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([8, 12]))
                .width(Length::Fill)
                .style(theme::error_box_style(p)),
            );
        }

        // AI model installer gate if base model isn't installed yet.
        let need_base_rembg = id == ToolId::RemoveBg && !self.rembg_ready;
        let need_upscale = id == ToolId::Upscale && !self.upscale_ready;
        if need_base_rembg || need_upscale {
            let which = if need_base_rembg {
                "Remove Background"
            } else {
                "Upscale AI"
            };
            let desc = if need_base_rembg {
                lang.pick(
                    "Downloads ONNX Runtime (DirectML) + Silueta model (~60 MB) into Hustfy\\tools\\ai\\ once. Removed cleanly on uninstall.",
                    "Tải ONNX Runtime (DirectML) và mô hình Silueta (~60 MB) vào Hustfy\\tools\\ai\\. Tự xóa sạch khi gỡ gói.",
                )
            } else {
                lang.pick(
                    "Downloads Real-ESRGAN Vulkan binary + models (~45 MB) into Hustfy\\tools\\ai\\ once. Removed cleanly on uninstall.",
                    "Tải Real-ESRGAN Vulkan và mô hình (~45 MB) vào Hustfy\\tools\\ai\\. Tự xóa sạch khi gỡ gói.",
                )
            };
            let install_card: Element<'_, ImageMessage> =
                if self.ai_installing.as_deref() == Some(which) {
                    container(
                        column![
                            row![
                                text(format!(
                                    "{} {:.0}%",
                                    hustfy_lib::i18n::localize_stage(lang, &self.ai_install_stage),
                                    self.ai_install_progress.clamp(0.0, 100.0)
                                ))
                                .size(12.5)
                                .color(p.text)
                                .width(Length::Fill),
                                button(text(lang.pick("Cancel", "Hủy")).size(11.5))
                                    .on_press(ImageMessage::CancelAiInstall)
                                    .padding(Padding::from([5, 10]))
                                    .style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                            progress_bar(0.0..=100.0, self.ai_install_progress.clamp(0.0, 100.0))
                                .girth(5.0)
                                .style(theme::progress_style(p)),
                        ]
                        .spacing(8),
                    )
                    .padding(20)
                    .width(Length::Fill)
                    .style(theme::card_style(p))
                    .into()
                } else {
                    container(
                        column![
                            text(if lang == Lang::Vi {
                                format!(
                                    "Cần gói AI offline cho {}",
                                    if need_base_rembg {
                                        "Tách nền AI"
                                    } else {
                                        "Phóng nét AI"
                                    }
                                )
                            } else {
                                format!("{} offline model required", which)
                            })
                            .size(13.5)
                            .color(p.text),
                            text(desc).size(11.5).color(p.muted),
                            button(text(lang.pick("Install in tools\\ai", "Cài đặt gói AI")).size(12.5))
                                .on_press_maybe(
                                    (self.ai_installing.is_none() && !self.is_busy())
                                        .then(|| ImageMessage::InstallAiModel(which.into())),
                                )
                                .padding(Padding::from([8, 16]))
                                .style(theme::primary_btn_style(p)),
                        ]
                        .spacing(10),
                    )
                    .padding(20)
                    .width(Length::Fill)
                    .style(theme::card_style(p))
                    .into()
                };
            body = body.push(install_card);
            return body.into();
        }

        let left_area = self.view_preview_or_files(id, p, dark, drag_hover, lang);
        let right_controls = self.view_controls(id, p, lang);

        let split = row![
            container(left_area)
                .width(Length::FillPortion(3))
                .height(Length::Fill),
            container(
                scrollable(right_controls)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p))
            )
            .width(Length::FillPortion(2))
            .height(Length::Fill),
        ]
        .spacing(14)
        .height(Length::Fill);

        body = body.push(split);

        if !self.results.is_empty() {
            let mut res_col = Column::new().spacing(6).width(Length::Fill);
            for r in &self.results {
                let is_deleted = self.missing_paths.contains(&r.path);
                let mut item_row = row![
                    column![
                        text(r.title.as_str())
                            .size(12.5)
                            .color(if is_deleted { p.muted } else { p.text }),
                        text(r.detail.as_str()).size(11.0).color(p.muted),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if is_deleted {
                    item_row = item_row.push(text(lang.pick("Deleted", "Đã xóa")).size(11.5).color(p.error_fg));
                } else {
                    item_row = item_row.push(text(lang.pick("Done", "Xong")).size(11.5).color(p.success));
                    if r.is_raster
                        && file_matches_tool_mode(id, &self.gif_studio_mode, &self.pdf_tool_mode, Path::new(&r.path))
                        && id != ToolId::QrCode
                        && id != ToolId::Compare
                        && !(id == ToolId::Base64 && self.b64_mode == "Decode")
                    {
                        item_row = item_row.push(tip(
                            button(text(lang.pick("Use as Input", "Dùng làm gốc")).size(11.0))
                                .on_press_maybe(
                                    (!self.is_busy())
                                        .then(|| ImageMessage::UseResultAsInput(r.path.clone())),
                                )
                                .padding(Padding::from([5, 8]))
                                .style(theme::secondary_btn_style(p)),
                            lang.pick("Feed this result back in as input", "Dùng kết quả này làm đầu vào"),
                            p,
                        ));
                    }
                    if r.is_raster {
                        let chain_opts: Vec<LocChoice> = chain_targets_for(id)
                            .iter()
                            .filter(|(t, _)| *t != id)
                            .map(|(t, _)| LocChoice {
                                key: format!("{:?}", t),
                                label: lang.tool_title(*t).to_string(),
                            })
                            .collect();
                        let r_path = r.path.clone();
                        item_row = item_row.push(
                            pick_list(chain_opts, None::<LocChoice>, move |choice| {
                                let target = chain_targets_for(id)
                                    .iter()
                                    .find(|(t, _)| format!("{:?}", t) == choice.key)
                                    .map(|(t, _)| *t)
                                    .unwrap_or(ToolId::Compress);
                                ImageMessage::ChainResultToTool {
                                    path: r_path.clone(),
                                    tool: target,
                                }
                            })
                            .placeholder(lang.pick("Continue in…", "Tiếp tục với…"))
                            .text_size(11.0)
                            .padding(Padding::from([4, 8]))
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        );
                        item_row = item_row.push(tip(
                            button(text(lang.pick("Copy", "Chép")).size(11.0))
                                .on_press(ImageMessage::CopyImageFile(r.path.clone()))
                                .padding(Padding::from([5, 8]))
                                .style(theme::secondary_btn_style(p)),
                            lang.pick("Copy image to clipboard", "Sao chép ảnh vào clipboard"),
                            p,
                        ));
                    }
                    item_row = item_row.push(tip(
                        button(icons::external_link(13.5, p.text))
                            .on_press(ImageMessage::OpenFile(r.path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Open file", "Mở tệp"),
                        p,
                    ));
                    item_row = item_row.push(tip(
                        button(icons::folder(14.0, p.text))
                            .on_press(ImageMessage::OpenPath(r.path.clone()))
                            .padding(Padding::from([5, 8]))
                            .style(theme::secondary_btn_style(p)),
                        lang.pick("Open file location", "Mở thư mục"),
                        p,
                    ));
                }
                res_col = res_col.push(
                    container(item_row)
                        .padding(Padding::from([8, 12]))
                        .width(Length::Fill)
                        .style(theme::card_style(p)),
                );
            }
            if self.results.len() > 2 {
                body = body.push(
                    scrollable(res_col)
                        .height(Length::Fixed(160.0))
                        .direction(theme::hidden_scroll_dir())
                        .style(theme::scroll_style(p)),
                );
            } else {
                body = body.push(res_col);
            }
        }

        body.into()
    }

    fn view_batch_queue_strip(&self, p: theme::Palette, lang: Lang) -> Option<Element<'_, ImageMessage>> {
        if self.files.len() <= 1 {
            return None;
        }
        let active_idx = self.active_preview_idx.min(self.files.len() - 1);
        let mut items = row![].spacing(6).align_y(Alignment::Center);
        for (idx, f) in self.files.iter().take(10).enumerate() {
            let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("file");
            let selected = idx == active_idx;
            items = items.push(
                container(
                    row![
                        button(text(name).size(10.5))
                            .on_press_maybe(
                                (!self.is_busy()).then_some(ImageMessage::SelectPreviewFile(idx))
                            )
                            .padding(Padding::from([1, 4]))
                            .style(theme::filter_btn_style(p, selected)),
                        button(icons::close(9.0, p.muted))
                            .on_press_maybe((!self.is_busy()).then_some(ImageMessage::RemoveFile(idx)))
                            .padding(Padding::from([1, 3]))
                            .style(theme::ghost_btn_style(p)),
                    ]
                    .spacing(3)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([2, 5]))
                .style(theme::card_style(p)),
            );
        }
        if self.files.len() > 10 {
            items = items.push(
                text(if lang == Lang::Vi {
                    format!("+{} tệp nữa", self.files.len() - 10)
                } else {
                    format!("+{} more", self.files.len() - 10)
                })
                .size(10.5)
                .color(p.muted),
            );
        }
        Some(items.wrap().vertical_spacing(4).into())
    }

    fn view_preview_or_files(
        &self,
        id: ToolId,
        p: theme::Palette,
        dark: bool,
        drag_hover: bool,
        lang: Lang,
    ) -> Element<'_, ImageMessage> {
        if id == ToolId::ExifMetadata && !self.exif_rows.is_empty() {
            let mut list = Column::new().spacing(4).width(Length::Fill);
            if let Some(strip) = self.view_batch_queue_strip(p, lang) {
                list = list.push(strip);
            }
            if self.files.len() > 1 {
                let active_path = self.active_preview_file();
                let active_name = active_path
                    .as_deref()
                    .and_then(|f| f.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                list = list.push(
                    text(if lang == Lang::Vi {
                        format!("{} tệp — đang xem thông tin của {}", self.files.len(), active_name)
                    } else {
                        format!("{} files queued — showing tags for {}", self.files.len(), active_name)
                    })
                    .size(11.0)
                    .color(p.muted),
                );
            }
            for (k, v) in &self.exif_rows {
                list = list.push(
                    row![
                        text(k.as_str()).size(11.5).color(p.muted).width(Length::FillPortion(2)),
                        text(v.as_str()).size(11.5).color(p.text).width(Length::FillPortion(3)),
                    ]
                    .spacing(8),
                );
            }
            return container(
                scrollable(list)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            )
            .padding(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card_style(p))
            .into();
        }

        if id == ToolId::Ocr {
            let editor = text_editor(&self.ocr_content)
                .placeholder(lang.pick(
                    "Extracted text will appear here — click Extract Text on the right.",
                    "Chữ nhận diện sẽ hiện ở đây — bấm Trích xuất chữ ở bên phải.",
                ))
                .on_action(ImageMessage::OcrEditorAction)
                .size(12.5)
                .padding(10)
                .height(Length::Fill)
                .style(theme::text_editor_style(p));
            let top_ocr = if let Some(ref handle) = self.preview_handle {
                let (pw, ph) = self.preview_size;
                Element::from(
                    row![
                        column![
                            container(
                                image_canvas::interactive_canvas_ex(
                                    handle.clone(),
                                    pw,
                                    ph,
                                    CanvasMode::Preview,
                                    self.zoom_factor(),
                                    self.pan,
                                    dark,
                                )
                                .map(ImageMessage::Canvas)
                            )
                            .width(Length::Fill)
                            .height(Length::Fill),
                            row![
                                space::horizontal(),
                                button(text(lang.pick("Fit", "Vừa khung")).size(10.5))
                                    .on_press(ImageMessage::SetZoomFit)
                                    .padding(Padding::from([2, 7]))
                                    .style(theme::filter_btn_style(
                                        p,
                                        self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Fit,
                                    )),
                                button(text("1:1").size(10.5))
                                    .on_press(ImageMessage::SetZoom100)
                                    .padding(Padding::from([2, 7]))
                                    .style(theme::filter_btn_style(
                                        p,
                                        self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Actual100,
                                    )),
                                button(text("200%").size(10.5))
                                    .on_press(ImageMessage::SetZoom200)
                                    .padding(Padding::from([2, 7]))
                                    .style(theme::filter_btn_style(
                                        p,
                                        self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Zoom200,
                                    )),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(4)
                        .width(Length::FillPortion(1))
                        .height(Length::Fill),
                        container(editor)
                            .width(Length::FillPortion(1))
                            .height(Length::Fill),
                    ]
                    .spacing(10)
                    .height(Length::Fill),
                )
            } else {
                container(
                    column![
                        icons::upload(18.0, p.muted),
                        text(lang.pick(
                            "Drop an image here or click Choose File.",
                            "Kéo thả ảnh vào đây hoặc bấm Chọn tệp.",
                        ))
                        .size(12.5)
                        .color(p.muted),
                    ]
                    .spacing(10)
                    .align_x(Alignment::Center),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::dropzone_style(p, drag_hover))
                .into()
            };
            return container(top_ocr)
                .padding(8)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::card_style(p))
                .into();
        }

        if id == ToolId::Base64 && !self.text_output.is_empty() {
            let display_str = if self.text_output.len() > 2_048 {
                let total_chars = self.text_output.chars().count();
                let preview: String = self.text_output.chars().take(2_048).collect();
                format!(
                    "{}…\n\n{}",
                    preview,
                    if lang == Lang::Vi {
                        format!(
                            "[Đang hiện 2.048 / {} ký tự — bấm Sao chép kết quả để lấy toàn bộ]",
                            total_chars
                        )
                    } else {
                        format!(
                            "[Showing first 2,048 of {} characters — click Copy Output for full text]",
                            total_chars
                        )
                    }
                )
            } else {
                self.text_output.clone()
            };
            return container(
                scrollable(text(display_str).size(12.0).color(p.text))
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            )
            .padding(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card_style(p))
            .into();
        }

        if (matches!(id, ToolId::Combine)
            || (id == ToolId::PdfStudio && self.pdf_tool_mode == "Images to PDF")
            || (id == ToolId::GifStudio && self.gif_studio_mode != "Extract Frames"))
            && !self.files.is_empty()
            && !(id == ToolId::Combine && self.combine_show_preview && self.preview_handle.is_some())
        {
            let mut list = Column::new().spacing(6).width(Length::Fill);
            for (idx, f) in self.files.iter().enumerate() {
                let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                list = list.push(
                    container(
                        row![
                            text(format!("{}. {}", idx + 1, name))
                                .size(12.0)
                                .color(p.text)
                                .width(Length::Fill),
                            button(text("↑").size(11.0))
                                .on_press_maybe((!self.is_busy()).then_some(ImageMessage::MoveFileUp(idx)))
                                .padding(Padding::from([3, 7]))
                                .style(theme::ghost_btn_style(p)),
                            button(text("↓").size(11.0))
                                .on_press_maybe(
                                    (!self.is_busy()).then_some(ImageMessage::MoveFileDown(idx))
                                )
                                .padding(Padding::from([3, 7]))
                                .style(theme::ghost_btn_style(p)),
                            button(icons::close(11.0, p.muted))
                                .on_press_maybe((!self.is_busy()).then_some(ImageMessage::RemoveFile(idx)))
                                .padding(Padding::from([4, 6]))
                                .style(theme::ghost_btn_style(p)),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill)
                    .style(theme::card_style(p)),
                );
            }
            return container(
                scrollable(list)
                    .height(Length::Fill)
                    .direction(theme::hidden_scroll_dir())
                    .style(theme::scroll_style(p)),
            )
            .padding(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card_style(p))
            .into();
        }

        // If Compare user picked Image B before Image A, still show Image B preview cleanly.
        if id == ToolId::Compare && self.preview_handle.is_none() {
            if let Some(b_img) = &self.compare_b_working {
                let (bw, bh) = (b_img.width(), b_img.height());
                let bh_handle = iced_image::Handle::from_rgba(bw, bh, b_img.to_rgba8().into_raw());
                let mut col = Column::new().spacing(4).height(Length::Fill);
                col = col
                    .push(
                        image_canvas::interactive_canvas_ex(
                            bh_handle,
                            bw,
                            bh,
                            CanvasMode::Preview,
                            self.zoom_factor(),
                            self.pan,
                            dark,
                        )
                        .map(ImageMessage::Canvas),
                    )
                    .push(container(
                        text(if lang == Lang::Vi {
                            format!(
                                "Ảnh B: {}×{} px — chọn thêm Ảnh A để so sánh",
                                self.second_orig_size.0, self.second_orig_size.1
                            )
                        } else {
                            format!(
                                "Image B: {}×{} px — choose Image A to compare",
                                self.second_orig_size.0, self.second_orig_size.1
                            )
                        })
                        .size(11.0)
                        .color(p.muted),
                    )
                    .padding(Padding::from([2, 4])));
                return container(col)
                    .padding(8)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(theme::card_style(p))
                    .into();
            }
        }
        if let Some(handle) = &self.preview_handle {
            let (pw, ph) = self.preview_size;
            let has_post_split = is_raster_result_tool(id) && self.result_preview_handle.is_some();
            let can_live_compare = !has_post_split
                && is_live_diff_tool(id)
                && self.orig_preview_handle.is_some();
            let show_live_split = can_live_compare && self.live_compare;
            let show_any_split_toggle = has_post_split || can_live_compare;

            let (canvas_handle, cw, ch, mode) = if self.peek_original {
                if let Some(orig_h) = &self.orig_preview_handle {
                    (
                        orig_h.clone(),
                        self.orig_preview_size.0,
                        self.orig_preview_size.1,
                        CanvasMode::Preview,
                    )
                } else {
                    (handle.clone(), pw, ph, CanvasMode::Preview)
                }
            } else {
                match id {
                _ if has_post_split && self.result_view_mode == "Result" => {
                    let rh = self.result_preview_handle.as_ref().unwrap();
                    (
                        rh.clone(),
                        self.result_preview_size.0,
                        self.result_preview_size.1,
                        CanvasMode::Preview,
                    )
                }
                _ if has_post_split => {
                    let base_h = self.orig_preview_handle.as_ref().unwrap_or(handle);
                    let (bw, bh) = if self.orig_preview_handle.is_some()
                        && self.orig_preview_size.0 > 0
                        && self.orig_preview_size.1 > 0
                    {
                        self.orig_preview_size
                    } else {
                        (pw, ph)
                    };
                    let after_h = self
                        .result_split_handle
                        .as_ref()
                        .or(self.result_preview_handle.as_ref())
                        .unwrap();
                    (
                        base_h.clone(),
                        bw,
                        bh,
                        CanvasMode::Compare {
                            other: Some((after_h.clone(), bw, bh)),
                            split: self.result_split,
                            split_active: true,
                            overlay_opacity: None,
                        },
                    )
                }
                _ if show_live_split => {
                    let orig_h = self.orig_preview_handle.as_ref().unwrap();
                    let (ow, oh) = self.orig_preview_size;
                    (
                        orig_h.clone(),
                        ow,
                        oh,
                        CanvasMode::Compare {
                            other: Some((handle.clone(), pw, ph)),
                            split: self.result_split,
                            split_active: true,
                            overlay_opacity: None,
                        },
                    )
                }
                ToolId::Crop => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::Crop {
                        rect: self.crop_rect,
                        aspect: self.crop_aspect_ratio(),
                        circle: self.crop_circle,
                    },
                ),
                ToolId::RotateStraighten => (handle.clone(), pw, ph, CanvasMode::Straighten),
                ToolId::BlurRedact => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::Redact {
                        boxes: self.redact_boxes.iter().map(|b| [b.x, b.y, b.w, b.h]).collect(),
                    },
                ),
                ToolId::ColorPicker => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::ColorPick {
                        point: self.picked_point,
                        hover_point: self.hover_point,
                        hover_color: self.hover_color.as_ref().map(|c| c.rgb),
                        hover_hex: self.hover_color.as_ref().map(|c| c.hex.clone()),
                    },
                ),
                ToolId::TextWatermark
                    if self.wm_kind != "Date Stamp"
                        && self.wm_pos != WatermarkPos::Tiled.label() =>
                {
                    (
                        handle.clone(),
                        pw,
                        ph,
                        CanvasMode::DragPoint {
                            point: self
                                .wm_custom_pos
                                .map(|(x, y)| [x, y])
                                .unwrap_or_else(|| watermark_pos_norm(parse_pos(&self.wm_pos))),
                        },
                    )
                }
                ToolId::Compare if self.compare_view == "Heatmap" => {
                    if let Some((dh, dw, dh_h)) = &self.compare_diff {
                        (dh.clone(), *dw, *dh_h, CanvasMode::Preview)
                    } else {
                        (handle.clone(), pw, ph, CanvasMode::Preview)
                    }
                }
                ToolId::Compare if self.compare_view == "Overlay" => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::Compare {
                        other: self
                            .compare_b_overlay_handle
                            .clone()
                            .map(|h| (h, pw, ph)),
                        split: self.compare_split,
                        split_active: false,
                        overlay_opacity: Some(self.compare_opacity),
                    },
                ),
                ToolId::Compare => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::Compare {
                        other: self
                            .compare_b_overlay_handle
                            .clone()
                            .map(|h| (h, pw, ph)),
                        split: self.compare_split,
                        split_active: self.compare_b_overlay_handle.is_some(),
                        overlay_opacity: None,
                    },
                ),
                _ => (handle.clone(), pw, ph, CanvasMode::Preview),
            }
            };

            let (disp_w, disp_h) = if id == ToolId::RotateStraighten
                && ((self.rotate_deg % 180) + 180) % 180 == 90
            {
                (self.orig_size.1, self.orig_size.0)
            } else {
                self.orig_size
            };
            let footer_text = if let Some(pages) = self.pdf_page_count {
                let name = self
                    .active_preview_file()
                    .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "PDF".into());
                if lang == Lang::Vi {
                    format!("{} · {} trang", name, pages)
                } else {
                    format!("{} · {} page{}", name, pages, if pages == 1 { "" } else { "s" })
                }
            } else if has_post_split {
                if lang == Lang::Vi {
                    format!(
                        "Trước {}×{} → Sau {}×{} (kéo vạch để so sánh)",
                        self.orig_size.0,
                        self.orig_size.1,
                        self.result_orig_size.0,
                        self.result_orig_size.1
                    )
                } else {
                    format!(
                        "Before {}×{} → After {}×{} (drag line to compare)",
                        self.orig_size.0,
                        self.orig_size.1,
                        self.result_orig_size.0,
                        self.result_orig_size.1
                    )
                }
            } else if show_live_split {
                lang.pick("Before / After (drag line to compare)", "Trước / Sau (kéo vạch để so sánh)").into()
            } else if id == ToolId::QrCode {
                lang.pick("Live QR preview", "Xem trước mã QR").into()
            } else if self.files.is_empty()
                || (id == ToolId::Base64 && self.b64_mode == "Decode")
            {
                format!("{}×{} px", disp_w, disp_h)
            } else if lang == Lang::Vi {
                format!("{}×{} px · {} tệp", disp_w, disp_h, self.files.len())
            } else {
                format!(
                    "{}×{} px · {} file{}",
                    disp_w,
                    disp_h,
                    self.files.len(),
                    if self.files.len() == 1 { "" } else { "s" }
                )
            };

            let mut footer_bar = row![text(footer_text).size(11.0).color(p.muted)]
                .spacing(5)
                .align_y(Alignment::Center)
                .push(space::horizontal());
            if show_any_split_toggle {
                let split_on = if has_post_split {
                    self.result_view_mode == "Split"
                } else {
                    self.live_compare
                };
                footer_bar = footer_bar.push(
                    button(text(lang.pick("Compare", "So sánh")).size(10.5))
                        .on_press(ImageMessage::ResultViewModeChanged(
                            if split_on { "Result" } else { "Split" }.into(),
                        ))
                        .padding(Padding::from([3, 7]))
                        .style(theme::filter_btn_style(p, split_on)),
                );
                if has_post_split {
                    footer_bar = footer_bar.push(
                        button(text(lang.pick("Edit", "Chỉnh sửa")).size(10.5))
                            .on_press(ImageMessage::ExitPostResultEdit)
                            .padding(Padding::from([3, 7]))
                            .style(theme::secondary_btn_style(p)),
                    );
                }
            }
            if let Some(pct) = self.zoom_pct_label() {
                footer_bar = footer_bar.push(
                    text(pct).size(10.5).color(p.muted),
                );
            }
            if self.peek_original && self.orig_preview_handle.is_some() {
                footer_bar = footer_bar.push(
                    container(
                        text(lang.pick("ORIGINAL", "ẢNH GỐC"))
                            .size(10.0)
                            .color(p.text),
                    )
                    .padding(Padding::from([2, 6]))
                    .style(theme::pill_style(p)),
                );
            }
            if self.orig_preview_handle.is_some()
                && (has_post_split || is_live_diff_tool(id))
            {
                let eye_btn = mouse_area(
                    container(icons::eye(
                        13.0,
                        if self.peek_original { p.text } else { p.muted },
                    ))
                    .padding(Padding::from([3, 6]))
                    .style(theme::pill_style(p)),
                )
                .on_press(ImageMessage::PeekOriginalStart)
                .on_release(ImageMessage::PeekOriginalEnd)
                .on_exit(ImageMessage::PeekOriginalEnd);
                footer_bar = footer_bar.push(tip(
                    eye_btn,
                    lang.pick("Hold (or Space) to view original", "Giữ (hoặc phím Space) xem ảnh gốc"),
                    p,
                ));
            }
            footer_bar = footer_bar
                .push(
                    button(text(lang.pick("Fit", "Vừa khung")).size(10.5))
                        .on_press(ImageMessage::SetZoomFit)
                        .padding(Padding::from([3, 7]))
                        .style(theme::filter_btn_style(
                            p,
                            self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Fit,
                        )),
                )
                .push(
                    button(text("1:1").size(10.5))
                        .on_press(ImageMessage::SetZoom100)
                        .padding(Padding::from([3, 7]))
                        .style(theme::filter_btn_style(
                            p,
                            self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Actual100,
                        )),
                )
                .push(
                    button(text("200%").size(10.5))
                        .on_press(ImageMessage::SetZoom200)
                        .padding(Padding::from([3, 7]))
                        .style(theme::filter_btn_style(
                            p,
                            self.zoom_custom.is_none() && self.zoom_mode == ZoomMode::Zoom200,
                        )),
                );

            let mut col = Column::new().spacing(4).height(Length::Fill);
            if let Some(strip) = self.view_batch_queue_strip(p, lang) {
                col = col.push(strip);
            }
            col = col
                .push(
                    image_canvas::interactive_canvas_ex(
                        canvas_handle,
                        cw,
                        ch,
                        mode,
                        self.zoom_factor(),
                        self.pan,
                        dark,
                    )
                    .map(ImageMessage::Canvas),
                )
                .push(container(footer_bar).padding(Padding::from([2, 4])));

            return container(col)
                .padding(8)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::card_style(p))
                .into();
        }

        let prompt = match id {
            ToolId::QrCode => lang.pick(
                "Enter text or URL on the right, then click Generate QR.",
                "Nhập nội dung hoặc liên kết bên phải rồi nhấn Tạo mã QR.",
            ),
            ToolId::Base64 if self.b64_mode == "Decode" => lang.pick(
                "Paste Base64 or Data URL on the right.",
                "Dán chuỗi Base64 hoặc Data URL vào ô bên phải.",
            ),
            _ if !self.files.is_empty() => lang.pick(
                "File loaded. Adjust settings on the right and click Process.",
                "Đã nạp tệp. Chỉnh thông số bên phải rồi nhấn Xử lý.",
            ),
            _ => lang.pick(
                "Drop files here, paste an image (Ctrl+V), or click Choose File.",
                "Kéo thả tệp vào đây, dán ảnh (Ctrl+V) hoặc bấm Chọn tệp.",
            ),
        };
        let mut inner = Column::new().spacing(10).align_x(Alignment::Center);
        inner = inner.push(icons::upload(18.0, p.muted));
        inner = inner.push(text(prompt).size(12.5).color(p.muted).center());
        if let Some(strip) = self.view_batch_queue_strip(p, lang) {
            inner = inner.push(strip);
        }
        if id != ToolId::QrCode
            && !(id == ToolId::Base64 && self.b64_mode == "Decode")
            && self.files.is_empty()
        {
            inner = inner.push(
                button(text(lang.pick("Choose File", "Chọn tệp")).size(12.0))
                    .on_press_maybe((!self.is_busy()).then_some(ImageMessage::PickFiles))
                    .padding(Padding::from([7, 14]))
                    .style(theme::primary_btn_style(p)),
            );
        }
        container(inner)
            .padding(24)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(theme::dropzone_style(p, drag_hover))
            .into()
    }

    fn view_controls(&self, id: ToolId, p: theme::Palette, lang: Lang) -> Element<'_, ImageMessage> {
        let mut c = Column::new().spacing(9).width(Length::Fill);

        let fmt_picker = |opts: Vec<&'static str>, current: &str| {
            let keys: Vec<String> = opts.into_iter().map(|s| s.to_string()).collect();
            let list = loc_choices(lang, &keys);
            pick_list(list, loc_selected(lang, current), |ch| {
                ImageMessage::FormatChanged(ch.key)
            })
            .text_size(12.0)
            .padding(Padding::from([6, 10]))
            .width(Length::Fill)
            .style(theme::pick_style(p))
            .menu_style(theme::menu_style(p))
        };

        let run_label = match id {
            ToolId::QrCode => lang.pick("Generate QR", "Tạo mã QR"),
            ToolId::Ocr => lang.pick("Extract Text", "Quét chữ"),
            ToolId::RemoveBg if self.files.len() > 1 => lang.pick("Remove Backgrounds", "Tách nền hàng loạt"),
            ToolId::RemoveBg => lang.pick("Remove Background", "Tách nền"),
            ToolId::Upscale if self.files.len() > 1 => lang.pick("Upscale Images", "Nâng nét hàng loạt"),
            ToolId::Upscale => lang.pick("Upscale Image", "Nâng nét ảnh"),
            ToolId::ExifMetadata => lang.pick("Strip Metadata & Save Copy", "Xóa EXIF & lưu bản sao"),
            ToolId::Base64 if self.b64_mode == "Decode" => lang.pick("Decode to Image", "Giải mã thành ảnh"),
            ToolId::Base64 => lang.pick("Encode Base64", "Mã hóa Base64"),
            _ => lang.pick("Process & Save", "Xử lý & Lưu"),
        };

        match id {
            ToolId::Compress => {
                let has_svg = self.files.iter().any(|f| file_ext_lower(f) == "svg");
                let has_gif = self.files.iter().any(|f| file_ext_lower(f) == "gif");
                let has_raster = self.files.is_empty()
                    || self
                        .files
                        .iter()
                        .any(|f| !matches!(file_ext_lower(f).as_str(), "svg" | "gif"));
                if has_raster {
                    let modes: Vec<String> = ["Quality %", "Target KB"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    c = c.push(
                        pick_list(
                            loc_choices(lang, &modes),
                            loc_selected(lang, &self.compress_mode),
                            |ch| ImageMessage::CompressModeChanged(ch.key),
                        )
                        .text_size(12.0)
                        .padding(Padding::from([6, 10]))
                        .width(Length::Fill)
                        .style(theme::pick_style(p))
                        .menu_style(theme::menu_style(p)),
                    );
                    if self.compress_mode == "Target KB" {
                        let fmts: Vec<String> =
                            ["jpg", "webp", "png"].iter().map(|s| s.to_string()).collect();
                        c = c
                            .push(text(lang.pick("Target max size (KB)", "Dung lượng tối đa (KB)")).size(11.5).color(p.muted))
                            .push(
                                text_input("200", &self.opt_target_kb)
                                    .on_input(ImageMessage::TargetKbChanged)
                                    .on_submit(ImageMessage::Run)
                                    .size(12.5)
                                    .padding(Padding::from([7, 10]))
                                    .style(theme::input_style(p)),
                            )
                            .push(text(lang.pick("Target format", "Định dạng đầu ra")).size(11.5).color(p.muted))
                            .push(
                                pick_list(
                                    fmts,
                                    Some(self.kb_format.clone()),
                                    ImageMessage::KbFormatChanged,
                                )
                                .text_size(12.0)
                                .padding(Padding::from([6, 10]))
                                .width(Length::Fill)
                                .style(theme::pick_style(p))
                                .menu_style(theme::menu_style(p)),
                            );
                    } else {
                        c = c
                            .push(
                                text(format!("{}: {}%", lang.pick("Quality", "Chất lượng"), self.opt_quality))
                                    .size(12.0)
                                    .color(p.text),
                            )
                            .push(
                                slider(10..=100, self.opt_quality, ImageMessage::QualityChanged)
                                    .style(theme::slider_style(p)),
                            );
                        if self.compress_est_loading {
                            c = c.push(
                                text(lang.pick("Estimating size…", "Đang ước tính dung lượng…"))
                                    .size(11.0)
                                    .color(p.muted),
                            );
                        } else if let Some((orig_b, est_b)) = self.compress_est {
                            let pct = if orig_b > 0 {
                                ((est_b as f64 - orig_b as f64) / orig_b as f64 * 100.0).round()
                            } else {
                                0.0
                            };
                            let lbl = format!(
                                "{} → ~{} ({:+.0}%)",
                                Self::format_bytes_short(orig_b),
                                Self::format_bytes_short(est_b),
                                pct
                            );
                            c = c.push(
                                text(lbl)
                                    .size(11.5)
                                    .color(if est_b < orig_b { p.success } else { p.muted }),
                            );
                        }
                        c = c
                            .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.5).color(p.muted))
                            .push(fmt_picker(
                                vec!["original", "jpg", "png", "webp"],
                                &self.opt_format,
                            ));
                    }
                }
                if has_gif {
                    let colors: Vec<String> = ["32", "64", "128", "256"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    c = c
                        .push(text(lang.pick("GIF max colors", "Số màu tối đa (GIF)")).size(11.5).color(p.muted))
                        .push(
                            pick_list(
                                colors,
                                Some(self.gif_colors.clone()),
                                ImageMessage::GifColorsChanged,
                            )
                            .text_size(12.0)
                            .padding(Padding::from([6, 10]))
                            .width(Length::Fill)
                            .style(theme::pick_style(p))
                            .menu_style(theme::menu_style(p)),
                        )
                        .push(
                            text(format!("{}: {}%", lang.pick("GIF scale", "Tỉ lệ GIF"), self.gif_scale))
                                .size(12.0)
                                .color(p.text),
                        )
                        .push(
                            slider(25..=100, self.gif_scale, ImageMessage::GifScaleChanged)
                                .style(theme::slider_style(p)),
                        );
                }
                if has_svg {
                    c = c.push(
                        text(lang.pick(
                            "SVG files are minified losslessly (removes comments, metadata & bloat while keeping CDATA & scripts).",
                            "Tệp SVG được rút gọn không giảm chất lượng (xóa ghi chú và dữ liệu thừa).",
                        ))
                            .size(11.0)
                            .color(p.muted),
                    );
                }
            }
            ToolId::ExifMetadata => {
                c = c.push(text(lang.pick(
                    "Losslessly strips EXIF/XMP/GPS/comments from JPG, PNG & GIF without re-encoding pixels.",
                    "Xóa sạch EXIF, XMP, GPS khỏi ảnh JPG, PNG và GIF mà không làm giảm chất lượng.",
                )).size(11.5).color(p.muted));
                if !self.exif_rows.is_empty() {
                    let report = self.exif_rows.iter().map(|(k, v)| format!("{}: {}", k, v)).collect::<Vec<_>>().join("\n");
                    c = c.push(button(text(if self.copied_flash {
                        lang.pick("Copied!", "Đã chép!")
                    } else {
                        lang.pick("Copy Report", "Sao chép báo cáo")
                    }).size(12.0)).on_press(ImageMessage::CopyText(report)).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)));
                }
            }
            ToolId::Resize => {
                let r_modes: Vec<String> = ResizeMode::ALL.iter().map(|m| m.label().to_string()).collect();
                let r_mode = parse_resize_mode(&self.resize_mode);
                let live_dims = (self.orig_size.0 > 0 && self.orig_size.1 > 0).then(|| {
                    let (ow, oh) = self.orig_size;
                    let tw = parse_u32(&self.resize_w);
                    let th = parse_u32(&self.resize_h);
                    let pct = self.resize_pct.trim().parse::<f32>().ok().filter(|v| *v > 0.0);
                    geometry::compute_resized_dims_ex(
                        ow,
                        oh,
                        tw,
                        th,
                        r_mode,
                        pct,
                        self.resize_no_upscale,
                    )
                });
                c = c
                    .push(row![
                        column![text(lang.pick("Width (px)", "Rộng (px)")).size(11.0).color(p.muted), text_input(lang.pick("auto", "tự động"), &self.resize_w).on_input(ImageMessage::ResizeWChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                        column![text(lang.pick("Height (px)", "Cao (px)")).size(11.0).color(p.muted), text_input(lang.pick("auto", "tự động"), &self.resize_h).on_input(ImageMessage::ResizeHChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                    ].spacing(8));
                if let Some((lw, lh)) = live_dims {
                    c = c.push(text(format!("{}: {} × {} px", lang.pick("Output", "Kích thước xuất"), lw, lh)).size(11.5).color(p.muted));
                }
                c = c
                    .push(text(lang.pick("Resize mode", "Chế độ co dãn")).size(11.0).color(p.muted))
                    .push(pick_list(loc_choices(lang, &r_modes), loc_selected(lang, &self.resize_mode), |ch| ImageMessage::ResizeModeChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(checkbox(self.resize_no_upscale).label(lang.pick("Don't upscale smaller images", "Không phóng to ảnh nhỏ hơn")).on_toggle(ImageMessage::ResizeNoUpscaleToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(lang.pick("Or scale by % (overrides W/H)", "Hoặc đổi theo % (ưu tiên hơn Rộng/Cao)")).size(11.0).color(p.muted))
                    .push(text_input(lang.pick("e.g. 50", "vd: 50"), &self.resize_pct).on_input(ImageMessage::ResizePctChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(text(lang.pick("Quick presets", "Cỡ nhanh")).size(11.0).color(p.muted))
                    .push(row![
                        button(text("50%").size(10.5)).on_press(ImageMessage::ResizePreset("50%")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1920×1080").size(10.5)).on_press(ImageMessage::ResizePreset("1920x1080")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1280×720").size(10.5)).on_press(ImageMessage::ResizePreset("1280x720")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1080×1080").size(10.5)).on_press(ImageMessage::ResizePreset("1080x1080")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1080×1920").size(10.5)).on_press(ImageMessage::ResizePreset("1080x1920")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                    ].spacing(5).wrap().vertical_spacing(5))
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.5).color(p.muted))
                    .push(fmt_picker(vec!["original", "png", "jpg", "webp", "gif"], &self.opt_format));
            }
            ToolId::Crop => {
                let aspects: Vec<String> = ["Free", "1:1", "16:9", "4:3", "3:2", "9:16"].iter().map(|s| s.to_string()).collect();
                let (ow, oh) = self.orig_size;
                let cw_px = (self.crop_rect[2] * ow as f32).round() as u32;
                let ch_px = (self.crop_rect[3] * oh as f32).round() as u32;
                let cx_px = (self.crop_rect[0] * ow as f32).round() as u32;
                let cy_px = (self.crop_rect[1] * oh as f32).round() as u32;
                c = c
                    .push(text(lang.pick(
                        "Drag corners/edges to resize, inside to move, outside to redraw, or enter pixels.",
                        "Kéo góc/cạnh để đổi cỡ, kéo giữa để di chuyển, kéo ngoài để vẽ lại hoặc nhập pixel.",
                    )).size(11.5).color(p.muted))
                    .push(text(format!("{}: {} × {} px ({}, {})", lang.pick("Selection", "Vùng chọn"), cw_px, ch_px, cx_px, cy_px)).size(12.0).color(p.text))
                    .push(row![
                        column![text("X (px)").size(10.5).color(p.muted), text_input("0", &self.crop_x_str).on_input(|v| ImageMessage::CropInputChanged { field: 'x', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                        column![text("Y (px)").size(10.5).color(p.muted), text_input("0", &self.crop_y_str).on_input(|v| ImageMessage::CropInputChanged { field: 'y', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                    ].spacing(8))
                    .push(row![
                        column![text("W (px)").size(10.5).color(p.muted), text_input("1", &self.crop_w_str).on_input(|v| ImageMessage::CropInputChanged { field: 'w', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                        column![text("H (px)").size(10.5).color(p.muted), text_input("1", &self.crop_h_str).on_input(|v| ImageMessage::CropInputChanged { field: 'h', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                    ].spacing(8));
                if self.crop_circle {
                    c = c.push(text(lang.pick("Aspect ratio: 1:1 (locked by circle crop)", "Tỉ lệ: 1:1 (khóa khi cắt hình tròn)")).size(11.5).color(p.muted));
                } else {
                    c = c.push(pick_list(loc_choices(lang, &aspects), loc_selected(lang, &self.crop_aspect), |ch| ImageMessage::CropAspectChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                }
                c = c.push(checkbox(self.crop_circle).label(lang.pick("Circle crop (transparent PNG)", "Cắt hình tròn (PNG trong suốt)")).on_toggle(ImageMessage::CropCircleToggled).style(theme::checkbox_style(p)).text_size(12.0));
                if !self.crop_circle {
                    c = c
                        .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                }
                c = c.push(button(text(lang.pick("Reset box", "Đặt lại khung")).size(11.5)).on_press(ImageMessage::ResetCrop).padding(Padding::from([6, 10])).style(theme::secondary_btn_style(p)));
            }
            ToolId::RotateStraighten => {
                c = c
                    .push(text(format!("{}: {}°", lang.pick("Rotation", "Góc xoay"), self.rotate_deg)).size(12.0).color(p.text))
                    .push(row![
                        button(text("0°").size(11.5)).on_press(ImageMessage::RotateDegSet(0)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 0)),
                        button(text("90°").size(11.5)).on_press(ImageMessage::RotateDegSet(90)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 90)),
                        button(text("180°").size(11.5)).on_press(ImageMessage::RotateDegSet(180)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 180)),
                        button(text("270°").size(11.5)).on_press(ImageMessage::RotateDegSet(270)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 270)),
                    ].spacing(6).wrap().vertical_spacing(5))
                    .push(checkbox(self.flip_h).label(lang.pick("Flip horizontal", "Lật ngang")).on_toggle(ImageMessage::FlipHToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(checkbox(self.flip_v).label(lang.pick("Flip vertical", "Lật dọc")).on_toggle(ImageMessage::FlipVToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(format!("{}: {:.1}°", lang.pick("Fine angle", "Căn góc nhỏ"), self.straighten_angle)).size(12.0).color(p.text))
                    .push(slider(-45.0..=45.0, self.straighten_angle, ImageMessage::StraightenAngleChanged).step(0.5_f32).style(theme::slider_style(p)));
                if self.straighten_angle.abs() >= 0.05 {
                    c = c.push(checkbox(self.straighten_auto_crop).label(lang.pick("Auto-crop empty corners", "Tự cắt góc thừa")).on_toggle(ImageMessage::StraightenAutoCropToggled).style(theme::checkbox_style(p)).text_size(12.0));
                    if !self.straighten_auto_crop {
                        c = c
                            .push(text(lang.pick("Corner fill (transparent or hex)", "Màu nền góc (transparent hoặc hex)")).size(11.0).color(p.muted))
                            .push(hex_color_field("transparent", &self.straighten_bg, [255, 255, 255], true, ImageMessage::StraightenBgChanged, p));
                    }
                } else {
                    c = c.push(text(lang.pick(
                        "0° fine angle uses lossless / animated GIF fast path.",
                        "Để 0° sẽ xoay không giảm chất lượng (hỗ trợ cả GIF động).",
                    )).size(10.5).color(p.muted));
                }
                c = c.push(fmt_picker(vec!["original", "png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::Combine => {
                let modes: Vec<String> = ["Horizontal", "Vertical", "Grid"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(pick_list(loc_choices(lang, &modes), loc_selected(lang, &self.combine_mode), |ch| ImageMessage::CombineModeChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.combine_mode == "Grid" {
                    c = c.push(text(lang.pick("Grid columns", "Số cột lưới")).size(11.5).color(p.muted)).push(text_input("2", &self.combine_cols).on_input(ImageMessage::CombineColsChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
                }
                c = c
                    .push(text(lang.pick("Spacing (px)", "Khoảng cách (px)")).size(11.5).color(p.muted))
                    .push(text_input("12", &self.combine_spacing).on_input(ImageMessage::CombineSpacingChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(checkbox(self.combine_match_size).label(lang.pick("Match image height/width", "Đồng bộ kích thước các ảnh")).on_toggle(ImageMessage::CombineMatchSizeToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(lang.pick("Background (transparent or hex)", "Màu nền (transparent hoặc hex)")).size(11.0).color(p.muted))
                    .push(hex_color_field("transparent", &self.combine_bg, [255, 255, 255], true, ImageMessage::CombineBgChanged, p))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                if !self.results.is_empty() {
                    c = c.push(
                        button(
                            text(if self.combine_show_preview && self.preview_handle.is_some() {
                                lang.pick("Edit file order", "Sắp xếp lại tệp")
                            } else {
                                lang.pick("Show result", "Xem kết quả")
                            })
                            .size(11.5),
                        )
                        .on_press(ImageMessage::ToggleCombinePreview)
                        .padding(Padding::from([6, 10]))
                        .width(Length::Fill)
                        .style(theme::secondary_btn_style(p)),
                    );
                }
            }
            ToolId::TextWatermark => {
                let kinds: Vec<String> = ["Text", "Logo", "Date Stamp"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                c = c.push(
                    pick_list(
                        loc_choices(lang, &kinds),
                        loc_selected(lang, &self.wm_kind),
                        |ch| ImageMessage::WatermarkKindChanged(ch.key),
                    )
                    .text_size(12.0)
                    .padding(Padding::from([6, 10]))
                    .width(Length::Fill)
                    .style(theme::pick_style(p))
                    .menu_style(theme::menu_style(p)),
                );
                if self.wm_kind == "Date Stamp" {
                    let styles: Vec<String> = ["90s Film", "Clean Minimal"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    let positions: Vec<String> = WatermarkPos::ALL
                        .iter()
                        .filter(|pos| **pos != WatermarkPos::Tiled)
                        .map(|pos| pos.label().to_string())
                        .collect();
                    c = c
                        .push(text(lang.pick("Custom date (blank = EXIF / file date)", "Ngày tùy chỉnh (để trống = lấy theo ảnh)")).size(11.0).color(p.muted))
                        .push(text_input(lang.pick("e.g. '26 12 28", "vd: '26 12 28"), &self.date_custom).on_input(ImageMessage::DateCustomChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                        .push(pick_list(loc_choices(lang, &styles), loc_selected(lang, &self.date_style), |ch| ImageMessage::DateStyleChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                        .push(pick_list(loc_choices(lang, &positions), loc_selected(lang, &self.wm_pos), |ch| ImageMessage::WatermarkPosChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                        .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["original", "png", "jpg", "webp"], &self.opt_format));
                } else {
                    let positions: Vec<String> = WatermarkPos::ALL
                        .iter()
                        .map(|pos| pos.label().to_string())
                        .collect();
                    if self.wm_kind == "Text" {
                        let backdrop_ok = self.wm_pos != WatermarkPos::Tiled.label() && self.wm_angle.abs() < 0.5;
                        c = c
                            .push(text_input(lang.pick("Watermark or caption text", "Nhập chữ cần chèn"), &self.wm_text).on_input(ImageMessage::WatermarkTextChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                            .push(text(lang.pick("Text color (hex)", "Màu chữ (hex)")).size(11.0).color(p.muted))
                            .push(hex_color_field("#FFFFFF", &self.wm_color, [255, 255, 255], false, ImageMessage::WatermarkColorChanged, p));
                        if backdrop_ok {
                            c = c.push(checkbox(self.wm_backdrop).label(lang.pick("Dark pill backdrop (0° angle)", "Nền tối bo tròn (khi góc 0°)")).on_toggle(ImageMessage::AddTextBackdropToggled).style(theme::checkbox_style(p)).text_size(12.0));
                        }
                    } else {
                        c = c.push(button(text(self.logo_file.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or(lang.pick("Choose Logo", "Chọn logo"))).size(12.0)).on_press(ImageMessage::PickLogoFile).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)));
                    }
                    c = c
                        .push(text(format!("{}: {:.0}%", lang.pick("Opacity", "Độ đậm"), self.wm_opacity * 100.0)).size(11.5).color(p.text))
                        .push(slider(0.1..=1.0, self.wm_opacity, ImageMessage::WatermarkOpacityChanged).step(0.05_f32).style(theme::slider_style(p)))
                        .push(text(format!("{}: {:.0}%", lang.pick("Scale", "Kích cỡ"), self.wm_scale)).size(11.5).color(p.text))
                        .push(if self.wm_kind == "Logo" {
                            slider(5.0..=60.0, self.wm_scale.clamp(5.0, 60.0), ImageMessage::WatermarkScaleChanged).step(1.0_f32).style(theme::slider_style(p))
                        } else {
                            slider(2.0..=30.0, self.wm_scale.clamp(2.0, 30.0), ImageMessage::WatermarkScaleChanged).step(1.0_f32).style(theme::slider_style(p))
                        })
                        .push(text(format!("{}: {:.0}°", lang.pick("Rotation", "Góc xoay"), self.wm_angle)).size(11.5).color(p.text))
                        .push(slider(-90.0..=90.0, self.wm_angle, ImageMessage::WatermarkAngleChanged).step(5.0_f32).style(theme::slider_style(p)))
                        .push(pick_list(loc_choices(lang, &positions), loc_selected(lang, &self.wm_pos), |ch| ImageMessage::WatermarkPosChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                        .push(text(lang.pick("Tip: drag on preview to place freely.", "Mẹo: kéo trực tiếp trên ảnh để đặt vị trí.")).size(10.5).color(p.muted))
                        .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["original", "png", "jpg", "webp"], &self.opt_format));
                }
            }
            ToolId::ContrastDuotone => {
                let tones: Vec<String> = ["None", "Mono B&W", "Sepia", "Cyan / Navy", "Sunset", "Emerald"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(text(format!("{}: {:+.1} EV", lang.pick("Exposure", "Phơi sáng"), self.tone_exposure)).size(11.5).color(p.text))
                    .push(slider(-2.0..=2.0, self.tone_exposure, ImageMessage::ExposureChanged).step(0.1_f32).style(theme::slider_style(p)))
                    .push(text(format!("{}: {:+.0}%", lang.pick("Brightness", "Độ sáng"), self.tone_brightness * 100.0)).size(11.5).color(p.text))
                    .push(slider(-0.8..=0.8, self.tone_brightness, ImageMessage::BrightnessChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("{}: {:+.0}%", lang.pick("Contrast", "Tương phản"), self.tone_contrast * 100.0)).size(11.5).color(p.text))
                    .push(slider(-0.8..=1.0, self.tone_contrast, ImageMessage::ContrastChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("{}: {:+.0}%", lang.pick("Saturation", "Bão hòa màu"), self.tone_saturation * 100.0)).size(11.5).color(p.text))
                    .push(slider(-1.0..=1.0, self.tone_saturation, ImageMessage::SaturationChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("{}: {:+.0}%", lang.pick("Warmth", "Độ ấm"), self.tone_warmth * 100.0)).size(11.5).color(p.text))
                    .push(slider(-1.0..=1.0, self.tone_warmth, ImageMessage::WarmthChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("{}: {:.0}%", lang.pick("Sharpen", "Độ nét"), self.tone_sharpen * 100.0)).size(11.5).color(p.text))
                    .push(slider(0.0..=2.0, self.tone_sharpen, ImageMessage::SharpenChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(checkbox(self.tone_invert).label(lang.pick("Invert colors", "Đảo màu")).on_toggle(ImageMessage::InvertToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(lang.pick("Duotone preset", "Bộ lọc tông màu")).size(11.0).color(p.muted))
                    .push(pick_list(loc_choices(lang, &tones), loc_selected(lang, &self.tone_duotone), |ch| ImageMessage::DuotoneChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format))
                    .push(button(text(lang.pick("Reset", "Đặt lại")).size(11.5)).on_press(ImageMessage::ResetTone).padding(Padding::from([5, 10])).style(theme::secondary_btn_style(p)));
            }
            ToolId::BlurRedact => {
                let kinds: Vec<String> = ["Blur", "Pixelate", "Black Box"].iter().map(|s| s.to_string()).collect();
                let hint = if self.live_compare || self.result_preview_handle.is_some() {
                    lang.pick(
                        "Comparing Before/After — click Edit to draw more boxes.",
                        "Đang so sánh Trước/Sau — bấm Chỉnh sửa để vẽ thêm khung.",
                    )
                } else {
                    lang.pick(
                        "Drag rectangles over sensitive areas. Ctrl+Z undoes the last box.",
                        "Kéo vẽ khung lên vùng cần che. Nhấn Ctrl+Z để hoàn tác.",
                    )
                };
                c = c
                    .push(text(hint).size(11.5).color(p.muted))
                    .push(text(lang.pick("Redaction mode", "Kiểu che")).size(11.0).color(p.muted))
                    .push(pick_list(loc_choices(lang, &kinds), loc_selected(lang, &self.redact_kind), |ch| ImageMessage::RedactKindChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.redact_kind != "Black Box" {
                    c = c
                        .push(text(format!("{}: {}", lang.pick("Strength", "Mức độ"), self.redact_strength)).size(11.5).color(p.text))
                        .push(slider(4..=48, self.redact_strength, ImageMessage::RedactStrengthChanged).style(theme::slider_style(p)));
                }
                c = c
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format))
                    .push(row![
                        button(text(lang.pick("Undo", "Hoàn tác")).size(11.5)).on_press_maybe((!self.redact_boxes.is_empty()).then_some(ImageMessage::UndoRedact)).padding(Padding::from([6, 10])).style(theme::secondary_btn_style(p)),
                        button(text(lang.pick("Clear boxes", "Xóa tất cả khung")).size(11.5)).on_press_maybe((!self.redact_boxes.is_empty()).then_some(ImageMessage::ClearRedact)).padding(Padding::from([6, 10])).style(theme::ghost_btn_style(p)),
                    ].spacing(6));
            }
            ToolId::ScreenshotBeautifier => {
                let bgs: Vec<String> = BeautifyBg::ALL.iter().map(|b| b.label().to_string()).collect();
                c = c
                    .push(pick_list(loc_choices(lang, &bgs), loc_selected(lang, &self.beautify_bg), |ch| ImageMessage::BeautifyBgChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text(format!("{}: {}px", lang.pick("Padding", "Viền đệm"), self.beautify_pad)).size(11.5).color(p.text))
                    .push(slider(16..=160, self.beautify_pad, ImageMessage::BeautifyPadChanged).style(theme::slider_style(p)))
                    .push(text(format!("{}: {}px", lang.pick("Corner radius", "Bo góc"), self.beautify_radius)).size(11.5).color(p.text))
                    .push(slider(0..=40, self.beautify_radius, ImageMessage::BeautifyRadiusChanged).style(theme::slider_style(p)))
                    .push(checkbox(self.beautify_shadow).label(lang.pick("Drop shadow", "Đổ bóng")).on_toggle(ImageMessage::BeautifyShadowToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(checkbox(self.beautify_dots).label(lang.pick("Window header dots", "Thanh nút cửa sổ")).on_toggle(ImageMessage::BeautifyDotsToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::PdfStudio => {
                let pmodes: Vec<String> = ["Images to PDF", "Render Pages", "Extract Embedded"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                c = c.push(
                    pick_list(
                        loc_choices(lang, &pmodes),
                        loc_selected(lang, &self.pdf_tool_mode),
                        |ch| ImageMessage::PdfToolModeChanged(ch.key),
                    )
                    .text_size(12.0)
                    .padding(Padding::from([6, 10]))
                    .width(Length::Fill)
                    .style(theme::pick_style(p))
                    .menu_style(theme::menu_style(p)),
                );
                if self.pdf_tool_mode == "Images to PDF" {
                    let modes: Vec<String> = PdfPageMode::ALL.iter().map(|m| m.label().to_string()).collect();
                    c = c
                        .push(pick_list(loc_choices(lang, &modes), loc_selected(lang, &self.pdf_page_mode), |ch| ImageMessage::PdfPageModeChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                        .push(text(lang.pick("Margin (pt)", "Lề trang (pt)")).size(11.0).color(p.muted))
                        .push(text_input("24", &self.pdf_margin).on_input(ImageMessage::PdfMarginChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
                } else if self.pdf_tool_mode == "Extract Embedded" {
                    c = c.push(
                        text(lang.pick(
                            "Extracts embedded photos & masks in page order directly into a ZIP.",
                            "Tách toàn bộ ảnh gốc nhúng trong PDF theo thứ tự trang thành tệp ZIP.",
                        ))
                            .size(11.5)
                            .color(p.muted),
                    );
                } else {
                    let dpis: Vec<String> =
                        ["150", "200", "300"].iter().map(|s| s.to_string()).collect();
                    c = c
                        .push(text(lang.pick("Pages (e.g. all, 1-3, 3-, -5)", "Trang (vd: all, 1-3, 3-, -5)")).size(11.0).color(p.muted))
                        .push(text_input("all", &self.pdf_pages_spec).on_input(ImageMessage::PdfPagesSpecChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                        .push(text("DPI").size(11.0).color(p.muted))
                        .push(pick_list(dpis, Some(self.pdf_dpi.clone()), ImageMessage::PdfDpiChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                        .push(fmt_picker(vec!["png", "jpg", "webp", "bmp", "tiff"], &self.opt_format))
                        .push(checkbox(self.pdf_zip).label(lang.pick("Bundle multiple pages into ZIP", "Gom nhiều trang thành 1 tệp ZIP")).on_toggle(ImageMessage::PdfZipToggled).style(theme::checkbox_style(p)).text_size(12.0));
                }
            }
            ToolId::GifStudio => {
                let modes: Vec<String> = ["Create GIF", "Extract Frames"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                c = c.push(
                    pick_list(
                        loc_choices(lang, &modes),
                        loc_selected(lang, &self.gif_studio_mode),
                        |ch| ImageMessage::GifStudioModeChanged(ch.key),
                    )
                    .text_size(12.0)
                    .padding(Padding::from([6, 10]))
                    .width(Length::Fill)
                    .style(theme::pick_style(p))
                    .menu_style(theme::menu_style(p)),
                );
                if self.gif_studio_mode == "Extract Frames" {
                    c = c
                        .push(text(lang.pick("Frame format", "Định dạng khung hình")).size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                } else {
                    c = c
                        .push(text(format!("FPS: {}", self.gif_fps)).size(11.5).color(p.text))
                        .push(slider(1..=24, self.gif_fps, ImageMessage::GifFpsChanged).style(theme::slider_style(p)))
                        .push(text(lang.pick("Max width (px)", "Chiều rộng tối đa (px)")).size(11.0).color(p.muted))
                        .push(text_input("640", &self.gif_max_w).on_input(ImageMessage::GifMaxWidthChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
                }
            }
            ToolId::QrCode => {
                let ecs: Vec<String> = QrEcLevel::ALL.iter().map(|e| e.label().to_string()).collect();
                c = c
                    .push(text_input("https://...", &self.qr_text).on_input(ImageMessage::QrTextChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([7, 10])).style(theme::input_style(p)))
                    .push(row![
                        column![text(lang.pick("Foreground", "Màu mã")).size(11.0).color(p.muted), hex_color_field("#111111", &self.qr_fg, [17, 17, 17], false, ImageMessage::QrFgChanged, p)].spacing(4).width(Length::Fill),
                        column![text(lang.pick("Background", "Màu nền")).size(11.0).color(p.muted), hex_color_field("#FFFFFF", &self.qr_bg, [255, 255, 255], false, ImageMessage::QrBgChanged, p)].spacing(4).width(Length::Fill),
                    ].spacing(8))
                    .push(text(lang.pick("Error correction", "Mức sửa lỗi")).size(11.0).color(p.muted));
                if self.qr_logo_file.is_some() {
                    c = c.push(
                        text(lang.pick(
                            "H (30%) — locked for center logo",
                            "H (30%) — tự khóa khi có logo giữa",
                        ))
                        .size(11.5)
                        .color(p.muted),
                    );
                } else {
                    c = c.push(
                        pick_list(
                            loc_choices(lang, &ecs),
                            loc_selected(lang, &self.qr_ec),
                            |ch| ImageMessage::QrEcChanged(ch.key),
                        )
                        .text_size(12.0)
                        .padding(Padding::from([6, 10]))
                        .width(Length::Fill)
                        .style(theme::pick_style(p))
                        .menu_style(theme::menu_style(p)),
                    );
                }
                c = c
                    .push(row![
                        button(text(self.qr_logo_file.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or(lang.pick("Add Center Logo", "Thêm logo giữa"))).size(11.5))
                            .on_press(ImageMessage::PickQrLogoFile)
                            .padding(Padding::from([6, 10]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p)),
                        if self.qr_logo_file.is_some() {
                            Element::from(
                                button(icons::close(11.0, p.muted))
                                    .on_press(ImageMessage::ClearQrLogo)
                                    .padding(Padding::from([6, 8]))
                                    .style(theme::ghost_btn_style(p)),
                            )
                        } else {
                            space::horizontal().width(0).into()
                        },
                    ].spacing(6).align_y(Alignment::Center))
                    .push(text(lang.pick("Size (px)", "Kích thước (px)")).size(11.0).color(p.muted))
                    .push(text_input("512", &self.qr_size).on_input(ImageMessage::QrSizeChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(fmt_picker(vec!["png", "jpg", "svg", "pdf"], &self.opt_format));
            }
            ToolId::Base64 => {
                let modes: Vec<String> = ["Encode", "Decode"].iter().map(|s| s.to_string()).collect();
                c = c.push(pick_list(loc_choices(lang, &modes), loc_selected(lang, &self.b64_mode), |ch| ImageMessage::Base64ModeChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.b64_mode == "Encode" {
                    let fmts: Vec<String> = Base64Format::ALL.iter().map(|f| f.label().to_string()).collect();
                    c = c.push(pick_list(loc_choices(lang, &fmts), loc_selected(lang, &self.b64_fmt), |ch| ImageMessage::Base64FormatChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                    if !self.text_output.is_empty() {
                        c = c.push(button(text(if self.copied_flash {
                            lang.pick("Copied!", "Đã chép!")
                        } else {
                            lang.pick("Copy Output", "Sao chép kết quả")
                        }).size(12.5)).on_press(ImageMessage::CopyText(self.text_output.clone())).padding(Padding::from([9, 16])).width(Length::Fill).style(theme::primary_btn_style(p)));
                    }
                } else if self.b64_input.len() > 2_048 {
                    c = c.push(
                        container(
                            row![
                                text(format!("{} {}", lang.pick("Pasted", "Đã dán"), fmt_bytes(self.b64_input.len() as u64))).size(11.5).color(p.text).width(Length::Fill),
                                button(text(lang.pick("Clear", "Xóa")).size(11.0)).on_press(ImageMessage::Base64InputChanged(String::new())).padding(Padding::from([4, 8])).style(theme::ghost_btn_style(p)),
                                button(text(lang.pick("Paste", "Dán")).size(11.5)).on_press(ImageMessage::PasteBase64).padding(Padding::from([4, 8])).style(theme::secondary_btn_style(p)),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                        )
                        .padding(Padding::from([6, 8]))
                        .width(Length::Fill)
                        .style(theme::card_style(p)),
                    );
                } else {
                    c = c.push(row![
                        text_input(lang.pick("Paste Base64 or data:image/...", "Dán chuỗi Base64 hoặc data:image/..."), &self.b64_input).on_input(ImageMessage::Base64InputChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([7, 10])).width(Length::Fill).style(theme::input_style(p)),
                        button(text(lang.pick("Paste", "Dán")).size(11.5)).on_press(ImageMessage::PasteBase64).padding(Padding::from([7, 10])).style(theme::secondary_btn_style(p)),
                    ].spacing(6).align_y(Alignment::Center));
                }
            }
            ToolId::ColorPicker => {
                c = c.push(text(lang.pick(
                    "Hover to preview color live · click to lock & copy HEX.",
                    "Rê chuột để dò màu trực tiếp · nhấn để khóa và chép mã HEX.",
                )).size(11.5).color(p.muted));
                let display_sc = self.hover_color.as_ref().or(self.picked_color.as_ref());
                if let Some(sc) = display_sc {
                    let hex_copied = self.copied_tag.as_deref() == Some(sc.hex.as_str());
                    let rgba_txt = format!("rgba({}, {}, {}, {:.2})", sc.rgb[0], sc.rgb[1], sc.rgb[2], sc.alpha as f32 / 255.0);
                    let rgba_copied = self.copied_tag.as_deref() == Some(rgba_txt.as_str());
                    let hsl_txt = format!("hsl({}, {}%, {}%)", sc.hsl.0, sc.hsl.1, sc.hsl.2);
                    let hsl_copied = self.copied_tag.as_deref() == Some(hsl_txt.as_str());
                    c = c.push(
                        container(
                            column![
                                row![
                                    container(space::horizontal()).width(24).height(24).style(move |_| container::Style {
                                        background: Some(iced::Background::Color(iced::Color::from_rgb8(sc.rgb[0], sc.rgb[1], sc.rgb[2]))),
                                        border: iced::Border { color: p.border_strong, width: 1.0, radius: 5.0.into() },
                                        ..Default::default()
                                    }),
                                    text(sc.hex.as_str()).size(14.0).color(p.text),
                                    space::horizontal(),
                                    button(text(if hex_copied { lang.pick("Copied", "Đã chép") } else { "HEX" }).size(10.5)).on_press(ImageMessage::CopyText(sc.hex.clone())).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                                ].spacing(8).align_y(Alignment::Center),
                                row![
                                    text(format!("RGB: ({}, {}, {}) · A: {}", sc.rgb[0], sc.rgb[1], sc.rgb[2], sc.alpha)).size(11.0).color(p.muted).width(Length::Fill),
                                    button(text(if rgba_copied { lang.pick("Copied", "Đã chép") } else { "RGBA" }).size(10.0)).on_press(ImageMessage::CopyText(rgba_txt)).padding(Padding::from([2, 6])).style(theme::ghost_btn_style(p)),
                                ].align_y(Alignment::Center),
                                row![
                                    text(format!("HSL: ({}°, {}%, {}%)", sc.hsl.0, sc.hsl.1, sc.hsl.2)).size(11.0).color(p.muted).width(Length::Fill),
                                    button(text(if hsl_copied { lang.pick("Copied", "Đã chép") } else { "HSL" }).size(10.0)).on_press(ImageMessage::CopyText(hsl_txt)).padding(Padding::from([2, 6])).style(theme::ghost_btn_style(p)),
                                ].align_y(Alignment::Center),
                                text(format!(
                                    "{}: {:.2}:1 ({}) · {}: {:.2}:1 ({})",
                                    lang.pick("White", "Nền trắng"),
                                    sc.contrast_white,
                                    SampledColor::wcag_badge(sc.contrast_white),
                                    lang.pick("Black", "Nền đen"),
                                    sc.contrast_black,
                                    SampledColor::wcag_badge(sc.contrast_black)
                                ))
                                .size(10.8)
                                .color(p.muted),
                            ].spacing(6),
                        )
                        .padding(10)
                        .style(theme::card_style(p)),
                    );
                }
                if !self.palette.is_empty() {
                    let mut pal_row = row![].spacing(6);
                    for &(rgb, pct) in &self.palette {
                        let hex = format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]);
                        let rgb_c = rgb;
                        pal_row = pal_row.push(tip(
                            button(space::horizontal().width(22).height(22))
                                .on_press(ImageMessage::CopyText(hex.clone()))
                                .padding(0)
                                .style(move |_, _| button::Style {
                                    background: Some(iced::Background::Color(iced::Color::from_rgb8(rgb_c[0], rgb_c[1], rgb_c[2]))),
                                    border: iced::Border { color: p.border_strong, width: 1.0, radius: 4.0.into() },
                                    ..Default::default()
                                }),
                            format!("{} ({:.1}%)", hex, pct),
                            p,
                        ));
                    }
                    c = c
                        .push(text(lang.pick("Dominant palette (click to copy)", "Bảng màu chính (nhấn để chép)")).size(11.0).color(p.muted))
                        .push(pal_row.wrap().vertical_spacing(6));
                }
                return container(c).padding(12).style(theme::card_style(p)).into();
            }
            ToolId::Compare => {
                let views: Vec<String> = ["Split", "Overlay", "Heatmap"].iter().map(|s| s.to_string()).collect();
                let name_a = self
                    .files
                    .first()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or(lang.pick("Choose Image A", "Chọn ảnh A"));
                let name_b = self
                    .second_file
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or(lang.pick("Choose Image B", "Chọn ảnh B"));
                c = c
                    .push(text(lang.pick("Image A (left)", "Ảnh A (trái)")).size(11.0).color(p.muted))
                    .push(button(text(name_a).size(12.0)).on_press_maybe((!self.busy).then_some(ImageMessage::PickFirstCompareFile)).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)))
                    .push(text(lang.pick("Image B (right)", "Ảnh B (phải)")).size(11.0).color(p.muted))
                    .push(button(text(name_b).size(12.0)).on_press_maybe((!self.busy).then_some(ImageMessage::PickSecondFile)).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)))
                    .push(pick_list(loc_choices(lang, &views), loc_selected(lang, &self.compare_view), |ch| ImageMessage::CompareViewChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.compare_view == "Overlay" {
                    c = c
                        .push(text(format!("{}: {:.0}%", lang.pick("Overlay opacity", "Độ mờ chồng ảnh"), self.compare_opacity * 100.0)).size(11.5).color(p.text))
                        .push(slider(0.0..=1.0, self.compare_opacity, ImageMessage::CompareOpacityChanged).step(0.05_f32).style(theme::slider_style(p)));
                }
                if self.orig_size.0 > 0 && self.second_orig_size.0 > 0 && self.orig_size != self.second_orig_size {
                    c = c.push(text(format!(
                        "{}: A {}×{}, B {}×{}.",
                        lang.pick("Size mismatch", "Lệch kích thước"),
                        self.orig_size.0, self.orig_size.1, self.second_orig_size.0, self.second_orig_size.1
                    )).size(11.0).color(p.muted));
                }
                if let Some(sim) = self.compare_similarity {
                    c = c.push(text(format!("{}: {:.2}%", lang.pick("Similarity", "Độ giống nhau"), sim)).size(13.0).color(p.text));
                }
                if let (Some(psnr), Some(ssim)) = (self.compare_psnr, self.compare_ssim) {
                    let psnr_txt = if psnr.is_infinite() {
                        lang.pick("∞ dB (identical)", "∞ dB (giống hệt)").into()
                    } else {
                        format!("{:.2} dB", psnr)
                    };
                    c = c.push(text(format!("PSNR: {} · SSIM: {:.4}", psnr_txt, ssim)).size(11.5).color(p.muted));
                }
                if !self.files.is_empty() && self.second_file.is_some() {
                    c = c.push(row![
                        button(text(lang.pick("Export Diff", "Xuất khác biệt")).size(11.5))
                            .on_press_maybe((!self.busy).then_some(ImageMessage::ExportCompare { side_by_side: false }))
                            .padding(Padding::from([6, 10]))
                            .style(theme::secondary_btn_style(p)),
                        button(text(lang.pick("Side-by-Side", "Xuất cạnh nhau")).size(11.5))
                            .on_press_maybe((!self.busy).then_some(ImageMessage::ExportCompare { side_by_side: true }))
                            .padding(Padding::from([6, 10]))
                            .style(theme::secondary_btn_style(p)),
                    ].spacing(6).wrap().vertical_spacing(5));
                }
                c = c.push(text(lang.pick(
                    "Drag the vertical line on Split, blend with Overlay, or inspect Heatmap.",
                    "Kéo vạch giữa ở So sánh trượt, chỉnh độ mờ với Chồng mờ hoặc xem Bản đồ khác biệt.",
                )).size(11.0).color(p.muted));
                return container(c).padding(12).style(theme::card_style(p)).into();
            }
            ToolId::Ocr => {
                c = c
                    .push(text(lang.pick("Windows OCR language", "Ngôn ngữ nhận diện (Windows OCR)")).size(11.0).color(p.muted))
                    .push(pick_list(self.ocr_langs.clone(), Some(self.ocr_lang.clone()), ImageMessage::OcrLangChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if !self.ocr_actual_lang.is_empty() {
                    c = c.push(text(format!("{}: {}", lang.pick("Recognized using", "Đã nhận diện bằng"), self.ocr_actual_lang)).size(10.5).color(p.muted));
                }
                c = c.push(
                    button(text(lang.pick("Add Windows OCR languages...", "Thêm ngôn ngữ OCR trong Windows...")).size(11.0))
                        .on_press(ImageMessage::OpenWindowsLangSettings)
                        .padding(Padding::from([4, 8]))
                        .style(theme::ghost_btn_style(p)),
                );
                if !self.ocr_content.text().trim().is_empty() {
                    let txt = self.ocr_content.text();
                    c = c.push(row![
                        button(text(if self.copied_flash {
                            lang.pick("Copied!", "Đã chép!")
                        } else {
                            lang.pick("Copy Text", "Sao chép chữ")
                        }).size(12.0)).on_press(ImageMessage::CopyText(txt)).padding(Padding::from([6, 12])).style(theme::secondary_btn_style(p)),
                        button(text(lang.pick("Save .txt", "Lưu tệp .txt")).size(12.0)).on_press(ImageMessage::SaveOcrTxt).padding(Padding::from([6, 12])).style(theme::secondary_btn_style(p)),
                    ].spacing(6).wrap().vertical_spacing(5));
                }
            }
            ToolId::RemoveBg => {
                let models: Vec<String> = RembgModel::ALL.iter().map(|m| m.label().to_string()).collect();
                c = c
                    .push(text(lang.pick("AI model", "Mô hình AI")).size(11.0).color(p.muted))
                    .push(pick_list(loc_choices(lang, &models), loc_selected(lang, &self.rembg_model), |ch| ImageMessage::RemoveBgModelChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                let rembg_installing = self
                    .ai_installing
                    .as_deref()
                    .is_some_and(|n| n.contains("Remove Background"));
                if rembg_installing {
                    c = c.push(
                        column![
                            row![
                                text(format!("{} {:.0}%", hustfy_lib::i18n::localize_stage(lang, &self.ai_install_stage), self.ai_install_progress.clamp(0.0, 100.0))).size(11.0).color(p.text).width(Length::Fill),
                                button(text(lang.pick("Cancel", "Hủy")).size(10.5)).on_press(ImageMessage::CancelAiInstall).padding(Padding::from([3, 7])).style(theme::ghost_btn_style(p)),
                            ].align_y(Alignment::Center),
                            progress_bar(0.0..=100.0, self.ai_install_progress.clamp(0.0, 100.0)).girth(4.0).style(theme::progress_style(p)),
                        ].spacing(4),
                    );
                } else if !self.rembg_hq_ready {
                    c = c.push(
                        button(text(lang.pick("Download HQ ISNet 1024px (~170 MB)", "Tải bản chất lượng cao HQ (~170 MB)")).size(11.0))
                            .on_press_maybe(
                                (self.ai_installing.is_none() && !self.is_busy())
                                    .then(|| ImageMessage::InstallAiModel("Remove Background HQ".into())),
                            )
                            .padding(Padding::from([6, 10]))
                            .width(Length::Fill)
                            .style(theme::secondary_btn_style(p)),
                    );
                }
                c = c.push(checkbox(self.rembg_solid).label(lang.pick("Solid background color", "Đổ nền màu đặc")).on_toggle(ImageMessage::RemoveBgSolidToggled).style(theme::checkbox_style(p)).text_size(12.0));
                if self.rembg_solid {
                    c = c.push(hex_color_field("#FFFFFF", &self.rembg_hex, [255, 255, 255], false, ImageMessage::RemoveBgHexChanged, p));
                }
                c = c
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                    .push(fmt_picker(
                        if self.rembg_solid {
                            vec!["png", "webp", "jpg"]
                        } else {
                            vec!["png", "webp"]
                        },
                        &self.opt_format,
                    ))
                    .push(row![
                        button(text(lang.pick("Update AI", "Cập nhật gói AI")).size(10.5))
                            .on_press_maybe((self.ai_installing.is_none() && !self.is_busy()).then(|| ImageMessage::InstallAiModel("Repair Remove Background".into())))
                            .padding(Padding::from([4, 8]))
                            .style(theme::ghost_btn_style(p)),
                        button(text(lang.pick("Uninstall AI", "Gỡ gói AI")).size(10.5))
                            .on_press_maybe((self.ai_installing.is_none() && !self.is_busy()).then(|| ImageMessage::UninstallAiModel("Remove BG AI".into())))
                            .padding(Padding::from([4, 8]))
                            .style(theme::danger_btn_style(p)),
                    ].spacing(6));
            }
            ToolId::Upscale => {
                let scales: Vec<String> = ["2x (Fast)", "2x (HQ)", "4x"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                let modes: Vec<String> = UpscaleMode::ALL
                    .iter()
                    .filter(|m| **m != UpscaleMode::Fast2x)
                    .map(|m| m.label().to_string())
                    .collect();
                let selected_scale = match self.upscale_scale.as_str() {
                    "2x (Fast)" | "2x (HQ)" | "4x" => self.upscale_scale.clone(),
                    "2x" => "2x (HQ)".into(),
                    _ => "4x".into(),
                };
                c = c
                    .push(text(lang.pick("Scale", "Tỉ lệ phóng")).size(11.0).color(p.muted))
                    .push(pick_list(scales, Some(selected_scale.clone()), ImageMessage::UpscaleScaleChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if selected_scale != "2x (Fast)" {
                    c = c
                        .push(text(lang.pick("Mode", "Chế độ")).size(11.0).color(p.muted))
                        .push(pick_list(loc_choices(lang, &modes), loc_selected(lang, &self.upscale_mode), |ch| ImageMessage::UpscaleModeChanged(ch.key)).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                }
                c = c
                    .push(text(lang.pick(
                        "Tip: use 'Restore Blurry' on soft/out-of-focus photos.",
                        "Mẹo: chọn 'Phục hồi ảnh mờ' cho ảnh mờ hoặc mất nét.",
                    )).size(10.5).color(p.muted))
                    .push(text(lang.pick("Output format", "Định dạng đầu ra")).size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                let upscale_installing = self
                    .ai_installing
                    .as_deref()
                    .is_some_and(|n| n.contains("Upscale"));
                if upscale_installing {
                    c = c.push(
                        column![
                            row![
                                text(format!("{} {:.0}%", hustfy_lib::i18n::localize_stage(lang, &self.ai_install_stage), self.ai_install_progress.clamp(0.0, 100.0))).size(11.0).color(p.text).width(Length::Fill),
                                button(text(lang.pick("Cancel", "Hủy")).size(10.5)).on_press(ImageMessage::CancelAiInstall).padding(Padding::from([3, 7])).style(theme::ghost_btn_style(p)),
                            ].align_y(Alignment::Center),
                            progress_bar(0.0..=100.0, self.ai_install_progress.clamp(0.0, 100.0)).girth(4.0).style(theme::progress_style(p)),
                        ].spacing(4),
                    );
                } else {
                    c = c.push(row![
                        button(text(lang.pick("Update AI", "Cập nhật gói AI")).size(10.5))
                            .on_press_maybe((self.ai_installing.is_none() && !self.is_busy()).then(|| ImageMessage::InstallAiModel("Upscale AI".into())))
                            .padding(Padding::from([4, 8]))
                            .style(theme::ghost_btn_style(p)),
                        button(text(lang.pick("Uninstall AI", "Gỡ gói AI")).size(10.5))
                            .on_press_maybe((self.ai_installing.is_none() && !self.is_busy()).then(|| ImageMessage::UninstallAiModel("Upscale AI".into())))
                            .padding(Padding::from([4, 8]))
                            .style(theme::danger_btn_style(p)),
                    ].spacing(6));
                }
            }
        }

        if let Some((done, total, ref current)) = self.batch_progress {
            let pct = (done as f32 / total.max(1) as f32 * 100.0).clamp(0.0, 100.0);
            c = c.push(
                column![
                    text(format!("{} / {} — {}", done, total, current)).size(11.0).color(p.muted),
                    progress_bar(0.0..=100.0, pct).girth(4.0).style(theme::progress_style(p)),
                ].spacing(4),
            );
        }

        c = c.push(space::vertical().height(6));
        if self.busy {
            c = c.push(
                row![
                    button(text(lang.pick("Working...", "Đang xử lý...")).size(12.5))
                        .padding(Padding::from([9, 16]))
                        .width(Length::Fill)
                        .style(theme::primary_btn_style(p)),
                    button(text(lang.pick("Cancel", "Hủy")).size(12.0))
                        .on_press(ImageMessage::CancelWork)
                        .padding(Padding::from([9, 14]))
                        .style(theme::secondary_btn_style(p)),
                ]
                .spacing(8),
            );
        } else if id == ToolId::Base64 && self.b64_mode == "Encode" {
            // Live Base64 encoding already displays Copy Output as the primary button.
        } else if id == ToolId::RemoveBg
            && parse_rembg_model(&self.rembg_model) == RembgModel::HighQuality
            && !self.rembg_hq_ready
        {
            c = c.push(
                button(text(lang.pick("Download HQ ISNet 1024px (~170 MB)", "Tải bản HQ ISNet 1024px (~170 MB)")).size(12.0))
                    .on_press_maybe(
                        (self.ai_installing.is_none() && !self.is_busy())
                            .then(|| ImageMessage::InstallAiModel("Remove Background HQ".into())),
                    )
                    .padding(Padding::from([9, 16]))
                    .width(Length::Fill)
                    .style(theme::primary_btn_style(p)),
            );
        } else {
            let run_enabled = !self.ai_uninstalling
                && !(self.ai_installing.is_some()
                    && matches!(id, ToolId::RemoveBg | ToolId::Upscale))
                && !(id == ToolId::Combine && self.files.len() < 2);
            c = c.push(
                button(text(run_label).size(12.5))
                    .on_press_maybe(run_enabled.then_some(ImageMessage::Run))
                    .padding(Padding::from([9, 16]))
                    .width(Length::Fill)
                    .style(theme::primary_btn_style(p)),
            );
        }

        container(c)
            .padding(14)
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into()
    }
}

impl Drop for ImageWorkspace {
    fn drop(&mut self) {
        self.cleanup_pasted_temps();
    }
}
