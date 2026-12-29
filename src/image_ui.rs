use crate::icons;
use crate::image_canvas::{self, CanvasEvent, CanvasMode};
use crate::theme;
use hustfy_lib::downloader;
use hustfy_lib::image_tools::ai_ocr;
use hustfy_lib::image_tools::edit::{
    self, BeautifyBg, DateStampStyle, RedactBox, RedactKind, WatermarkMode, WatermarkPos,
};
use hustfy_lib::image_tools::geometry::{self, CombineLayout};
use hustfy_lib::image_tools::optimize;
use hustfy_lib::image_tools::pdf_gif::{self, PdfPageMode};
use hustfy_lib::image_tools::utilities::{self, Base64Format, SampledColor};
use hustfy_lib::image_tools::{
    self, all_tools, make_preview, tool_meta, PreviewBitmap, ToolCategory, ToolId,
};
use hustfy_lib::state::AppCore;
use iced::widget::image as iced_image;
use iced::widget::{
    button, checkbox, column, container, pick_list, progress_bar, row, scrollable, slider, space,
    text, text_input, tooltip, Column,
};
use iced::{clipboard, Alignment, Element, Length, Padding, Task};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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

#[derive(Debug, Clone)]
pub struct ToolResultSummary {
    pub title: String,
    pub detail: String,
    pub path: String,
}

pub type ColorFullLoad = (Arc<image::DynamicImage>, SampledColor, Vec<[u8; 3]>);

#[derive(Debug, Clone)]
pub enum ImageMessage {
    // Hub navigation
    SearchChanged(String),
    CategorySelected(ToolCategory),
    OpenTool(ToolId),
    BackToHub,

    // Files
    PickFiles,
    PickFirstCompareFile,
    PickSecondFile,
    PickLogoFile,
    FilesPicked(Vec<PathBuf>),
    FirstComparePicked(Option<PathBuf>),
    SecondFilePicked(Option<PathBuf>),
    LogoFilePicked(Option<PathBuf>),
    MoveFileUp(usize),
    MoveFileDown(usize),
    RemoveFile(usize),
    ClearFiles,

    // Preview & Canvas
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
        res: Result<(PreviewBitmap, f32), String>,
    },
    Canvas(CanvasEvent),

    // Optimize controls
    QualityChanged(u8),
    FormatChanged(String),
    TargetKbChanged(String),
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
    KeepAspectToggled(bool),
    CropAspectChanged(String),
    CropCircleToggled(bool),
    CropInputChanged { field: char, value: String },
    ResetCrop,
    RotateDegSet(i32),
    FlipHToggled(bool),
    FlipVToggled(bool),
    StraightenAngleChanged(f32),
    StraightenAutoCropToggled(bool),
    SplitRowsChanged(u32),
    SplitColsChanged(u32),
    CombineModeChanged(String),
    CombineColsChanged(String),
    CombineSpacingChanged(String),

    // Edit controls
    WatermarkKindChanged(String),
    WatermarkTextChanged(String),
    WatermarkOpacityChanged(f32),
    WatermarkScaleChanged(f32),
    WatermarkPosChanged(String),
    WatermarkColorChanged(String),
    AddTextValueChanged(String),
    AddTextSizeChanged(f32),
    AddTextXChanged(f32),
    AddTextYChanged(f32),
    AddTextBackdropToggled(bool),
    DateCustomChanged(String),
    DateStyleChanged(String),
    BrightnessChanged(f32),
    ContrastChanged(f32),
    SaturationChanged(f32),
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
    PixelBlockChanged(u32),
    PixelColorsChanged(u32),
    PixelSvgToggled(bool),

    // PDF & GIF controls
    PdfPageModeChanged(String),
    PdfMarginChanged(String),
    PdfPagesSpecChanged(String),
    PdfDpiChanged(String),
    PdfZipToggled(bool),
    GifFpsChanged(u8),
    GifMaxWidthChanged(String),

    // Utilities controls
    QrTextChanged(String),
    QrFgChanged(String),
    QrBgChanged(String),
    QrSizeChanged(String),
    Base64ModeChanged(String),
    Base64FormatChanged(String),
    Base64InputChanged(String),
    PasteBase64,
    Base64Pasted(Option<String>),
    FaviconPackToggled(bool),
    CompareViewChanged(String),
    CompareOpacityChanged(f32),
    ColorSampled {
        session: u64,
        res: Result<(SampledColor, Vec<[u8; 3]>), String>,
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
    SvgColorModeToggled(bool),
    SvgDetailChanged(u8),
    UrlInputChanged(String),
    PasteUrl,
    UrlPasted(Option<String>),
    UrlWChanged(String),
    UrlHChanged(String),
    UrlFullPageToggled(bool),

    // AI & OCR controls
    OcrLangChanged(String),
    OcrLangsLoaded(Vec<String>),
    AiStatusChecked { rembg: bool, upscale: bool },
    InstallAiModel(String),
    AiModelInstalled(Result<String, String>),
    RemoveBgSolidToggled(bool),
    RemoveBgHexChanged(String),
    UpscaleScaleChanged(String),
    UpscaleAnimeToggled(bool),

    // Execute & Results
    Run,
    ToggleCombinePreview,
    TaskDone {
        session: u64,
        res: Result<(Vec<ToolResultSummary>, Vec<String>), String>,
    },
    TextOutputReady {
        session: u64,
        res: Result<String, String>,
    },
    SaveOcrTxt,
    OpenPath(String),
    DismissError,
    ClearCopyFlash(u64),
}

pub struct ImageWorkspace {
    core: Arc<AppCore>,
    search: String,
    category: ToolCategory,
    active_tool: Option<ToolId>,

    files: Vec<PathBuf>,
    second_file: Option<PathBuf>,
    logo_file: Option<PathBuf>,

    preview_seq: u64,
    tool_session_seq: u64,
    preview_in_flight: bool,
    preview_dirty: bool,
    cached_working: Option<(PathBuf, Arc<image::DynamicImage>, u32, u32)>,
    color_full_rgba: Option<(PathBuf, Arc<image::DynamicImage>)>,
    cached_wm_logo: Option<(PathBuf, Arc<image::DynamicImage>)>,
    preview_handle: Option<iced_image::Handle>,
    preview_size: (u32, u32),
    orig_size: (u32, u32),
    pdf_page_count: Option<usize>,
    second_preview_seq: u64,
    second_handle: Option<iced_image::Handle>,
    second_size: (u32, u32),
    second_orig_size: (u32, u32),

    busy: bool,
    error: Option<String>,
    results: Vec<ToolResultSummary>,
    missing_paths: std::collections::HashSet<String>,
    text_output: String,
    copied_seq: u64,
    copied_flash: bool,

    // Optimize
    opt_quality: u8,
    opt_format: String,
    opt_target_kb: String,
    gif_colors: String,
    gif_scale: u8,
    exif_rows: Vec<(String, String)>,

    // Geometry
    resize_w: String,
    resize_h: String,
    resize_pct: String,
    resize_keep_aspect: bool,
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
    split_rows: u32,
    split_cols: u32,
    combine_mode: String,
    combine_cols: String,
    combine_spacing: String,
    combine_show_preview: bool,

    // Edit
    wm_kind: String,
    wm_text: String,
    wm_opacity: f32,
    wm_scale: f32,
    wm_pos: String,
    wm_color: String,
    add_text_val: String,
    add_text_size: f32,
    add_text_x: f32,
    add_text_y: f32,
    add_text_backdrop: bool,
    date_custom: String,
    date_style: String,
    tone_brightness: f32,
    tone_contrast: f32,
    tone_saturation: f32,
    tone_duotone: String,
    redact_boxes: Vec<RedactBox>,
    redact_kind: String,
    redact_strength: u32,
    beautify_pad: u32,
    beautify_radius: u32,
    beautify_shadow: bool,
    beautify_dots: bool,
    beautify_bg: String,
    pixel_block: u32,
    pixel_colors: u32,
    pixel_svg: bool,

    // PDF & GIF
    pdf_page_mode: String,
    pdf_margin: String,
    pdf_pages_spec: String,
    pdf_dpi: String,
    pdf_zip: bool,
    gif_fps: u8,
    gif_max_w: String,

    // Utilities
    qr_text: String,
    qr_fg: String,
    qr_bg: String,
    qr_size: String,
    b64_mode: String,
    b64_fmt: String,
    b64_input: String,
    favicon_pack: bool,
    picked_point: Option<[f32; 2]>,
    picked_color: Option<SampledColor>,
    palette: Vec<[u8; 3]>,
    compare_view: String,
    compare_split: f32,
    compare_opacity: f32,
    compare_a_working: Option<Arc<image::DynamicImage>>,
    compare_b_working: Option<Arc<image::DynamicImage>>,
    compare_b_fitted: Option<(u32, u32, Vec<u8>)>,
    compare_b_overlay_handle: Option<iced_image::Handle>,
    compare_split_handle: Option<iced_image::Handle>,
    compare_diff: Option<(iced_image::Handle, u32, u32)>,
    compare_similarity: Option<f32>,
    svg_color_mode: bool,
    svg_detail: u8,
    url_input: String,
    url_w: String,
    url_h: String,
    url_full_page: bool,

    // AI & OCR
    ocr_langs: Vec<String>,
    ocr_lang: String,
    rembg_ready: bool,
    upscale_ready: bool,
    ai_installing: Option<String>,
    ai_install_progress: f32,
    ai_install_stage: String,
    rembg_solid: bool,
    rembg_hex: String,
    upscale_scale: String,
    upscale_anime: bool,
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

fn allowed_formats_for_tool(id: ToolId) -> &'static [&'static str] {
    match id {
        ToolId::Compress => &["original", "png", "jpg", "webp"],
        ToolId::Resize => &["original", "png", "jpg", "webp", "gif"],
        ToolId::RotateFlip => &["original", "png", "jpg", "webp"],
        ToolId::Crop
        | ToolId::Straighten
        | ToolId::SplitGrid
        | ToolId::Combine
        | ToolId::Watermark
        | ToolId::AddText
        | ToolId::DateStamp
        | ToolId::ContrastDuotone
        | ToolId::BlurRedact
        | ToolId::ScreenshotBeautifier
        | ToolId::RemoveBg
        | ToolId::Upscale => &["png", "jpg", "webp"],
        ToolId::PdfToImages => &["png", "jpg", "webp", "bmp", "tiff"],
        ToolId::GifFrameExtractor => &["png", "jpg", "webp"],
        ToolId::QrCode => &["png", "jpg", "svg", "pdf"],
        ToolId::UrlToImage => &["png", "jpg", "webp", "pdf"],
        _ => &["png"],
    }
}

fn default_format_for_tool(id: ToolId) -> &'static str {
    if id == ToolId::UrlToImage {
        "png"
    } else {
        allowed_formats_for_tool(id)[0]
    }
}

fn is_previewable_raster_path(path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "bmp"
            | "tiff"
            | "tif"
            | "gif"
            | "svg"
            | "ico"
            | "qoi"
            | "tga"
    )
}

fn file_matches_tool(id: ToolId, path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match id {
        ToolId::PdfToImages | ToolId::ExtractPdfImages => ext == "pdf",
        ToolId::SvgCompress => ext == "svg",
        ToolId::GifCompress | ToolId::GifFrameExtractor => ext == "gif",
        ToolId::GifMaker => matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "bmp"
                | "tiff"
                | "tif"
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
        ToolId::QrCode | ToolId::UrlToImage => false,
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

fn short_tile_title(id: ToolId) -> &'static str {
    match id {
        ToolId::Compress => "Compress",
        ToolId::JpgSizeReducer => "JPG Reducer",
        ToolId::GifCompress => "GIF Compress",
        ToolId::SvgCompress => "SVG Compress",
        ToolId::ExifMetadata => "EXIF Data",
        ToolId::Resize => "Resize",
        ToolId::Crop => "Crop",
        ToolId::RotateFlip => "Rotate & Flip",
        ToolId::Straighten => "Straighten",
        ToolId::SplitGrid => "Image Split",
        ToolId::Combine => "Combine",
        ToolId::Watermark => "Watermark",
        ToolId::AddText => "Add Text",
        ToolId::DateStamp => "Date Stamp",
        ToolId::ContrastDuotone => "Tone & Color",
        ToolId::BlurRedact => "Blur / Redact",
        ToolId::ScreenshotBeautifier => "Frame Shot",
        ToolId::PixelArt => "Pixel Art",
        ToolId::ImagesToPdf => "Images to PDF",
        ToolId::PdfToImages => "PDF to Images",
        ToolId::ExtractPdfImages => "PDF Images",
        ToolId::GifMaker => "GIF Maker",
        ToolId::GifFrameExtractor => "GIF Frames",
        ToolId::QrCode => "QR Code",
        ToolId::Base64 => "Base64",
        ToolId::Favicon => "Favicon / ICO",
        ToolId::ColorPicker => "Color Picker",
        ToolId::Compare => "Compare",
        ToolId::ImageToSvg => "Image to SVG",
        ToolId::UrlToImage => "URL to Image",
        ToolId::Ocr => "OCR Text",
        ToolId::RemoveBg => "Remove BG",
        ToolId::Upscale => "Upscale AI",
    }
}

impl ImageWorkspace {
    pub fn new(core: Arc<AppCore>) -> Self {
        let rembg_ready = ai_ocr::is_rembg_ready(&core.app_data_dir);
        let upscale_ready = ai_ocr::is_upscale_ready(&core.app_data_dir);
        Self {
            core,
            search: String::new(),
            category: ToolCategory::All,
            active_tool: None,
            files: Vec::new(),
            second_file: None,
            logo_file: None,
            preview_seq: 0,
            tool_session_seq: 0,
            preview_in_flight: false,
            preview_dirty: false,
            cached_working: None,
            color_full_rgba: None,
            cached_wm_logo: None,
            preview_handle: None,
            preview_size: (0, 0),
            orig_size: (0, 0),
            pdf_page_count: None,
            second_preview_seq: 0,
            second_handle: None,
            second_size: (0, 0),
            second_orig_size: (0, 0),
            busy: false,
            error: None,
            results: Vec::new(),
            missing_paths: std::collections::HashSet::new(),
            text_output: String::new(),
            copied_seq: 0,
            copied_flash: false,

            opt_quality: 82,
            opt_format: "original".into(),
            opt_target_kb: "200".into(),
            gif_colors: "128".into(),
            gif_scale: 100,
            exif_rows: Vec::new(),

            resize_w: String::new(),
            resize_h: String::new(),
            resize_pct: String::new(),
            resize_keep_aspect: true,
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
            split_rows: 2,
            split_cols: 2,
            combine_mode: "Horizontal".into(),
            combine_cols: "2".into(),
            combine_spacing: "12".into(),
            combine_show_preview: false,

            wm_kind: "Text".into(),
            wm_text: "© Hustfy".into(),
            wm_opacity: 0.55,
            wm_scale: 6.0,
            wm_pos: WatermarkPos::BottomRight.label().into(),
            wm_color: "#FFFFFF".into(),
            add_text_val: "Sample text".into(),
            add_text_size: 42.0,
            add_text_x: 0.5,
            add_text_y: 0.5,
            add_text_backdrop: true,
            date_custom: String::new(),
            date_style: "90s Film".into(),
            tone_brightness: 0.0,
            tone_contrast: 0.0,
            tone_saturation: 0.0,
            tone_duotone: "None".into(),
            redact_boxes: Vec::new(),
            redact_kind: "Blur".into(),
            redact_strength: 14,
            beautify_pad: 64,
            beautify_radius: 14,
            beautify_shadow: true,
            beautify_dots: true,
            beautify_bg: BeautifyBg::Midnight.label().into(),
            pixel_block: 10,
            pixel_colors: 16,
            pixel_svg: false,

            pdf_page_mode: PdfPageMode::Fit.label().into(),
            pdf_margin: "24".into(),
            pdf_pages_spec: "all".into(),
            pdf_dpi: "200".into(),
            pdf_zip: true,
            gif_fps: 8,
            gif_max_w: "640".into(),

            qr_text: "https://github.com/hngoos/hustfy".into(),
            qr_fg: "#111111".into(),
            qr_bg: "#FFFFFF".into(),
            qr_size: "512".into(),
            b64_mode: "Encode".into(),
            b64_fmt: Base64Format::DataUrl.label().into(),
            b64_input: String::new(),
            favicon_pack: false,
            picked_point: None,
            picked_color: None,
            palette: Vec::new(),
            compare_view: "Split".into(),
            compare_split: 0.5,
            compare_opacity: 0.5,
            compare_a_working: None,
            compare_b_working: None,
            compare_b_fitted: None,
            compare_b_overlay_handle: None,
            compare_split_handle: None,
            compare_diff: None,
            compare_similarity: None,
            svg_color_mode: true,
            svg_detail: 6,
            url_input: String::new(),
            url_w: "1280".into(),
            url_h: "800".into(),
            url_full_page: false,

            ocr_langs: vec!["auto".into()],
            ocr_lang: "auto".into(),
            rembg_ready,
            upscale_ready,
            ai_installing: None,
            ai_install_progress: 0.0,
            ai_install_stage: String::new(),
            rembg_solid: false,
            rembg_hex: "#FFFFFF".into(),
            upscale_scale: "4x".into(),
            upscale_anime: false,
        }
    }

    pub fn has_active_tool(&self) -> bool {
        self.active_tool.is_some()
    }

    pub fn is_busy(&self) -> bool {
        self.busy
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
            src.resize_exact(rw, rh, image::imageops::FilterType::Triangle).to_rgba8()
        };
        let ox = ((tw.saturating_sub(rw)) / 2) as i64;
        let oy = ((th.saturating_sub(rh)) / 2) as i64;
        image::imageops::overlay(&mut canvas, &resized, ox, oy);
        canvas.into_raw()
    }

    fn rebuild_compare_buffers(&mut self) {
        let (Some(a), Some(b)) = (&self.compare_a_working, &self.compare_b_working) else {
            self.compare_b_fitted = None;
            self.compare_b_overlay_handle = None;
            self.compare_split_handle = None;
            return;
        };
        let (aw, ah) = (a.width(), a.height());
        let b_rgba = Self::fit_contain_rgba(b.as_ref(), aw, ah);
        self.compare_b_overlay_handle = Some(iced_image::Handle::from_rgba(aw, ah, b_rgba.clone()));
        self.compare_b_fitted = Some((aw, ah, b_rgba));
        self.rebuild_compare_split();
    }

    fn rebuild_compare_split(&mut self) {
        let (Some(a), Some((bw, bh, b_rgba))) = (&self.compare_a_working, &self.compare_b_fitted) else {
            self.compare_split_handle = None;
            return;
        };
        let aw = a.width();
        let ah = a.height();
        if aw != *bw || ah != *bh || aw == 0 || ah == 0 {
            self.compare_split_handle = None;
            return;
        }
        let a_rgba = a.to_rgba8();
        let a_raw = a_rgba.as_raw();
        let split_px = ((self.compare_split.clamp(0.0, 1.0) * aw as f32).round() as usize).min(aw as usize);
        let row_bytes = aw as usize * 4;
        let left_bytes = split_px * 4;
        let mut out = vec![0u8; row_bytes * ah as usize];
        for y in 0..ah as usize {
            let off = y * row_bytes;
            if left_bytes > 0 {
                out[off..off + left_bytes].copy_from_slice(&a_raw[off..off + left_bytes]);
            }
            if left_bytes < row_bytes {
                out[off + left_bytes..off + row_bytes]
                    .copy_from_slice(&b_rgba[off + left_bytes..off + row_bytes]);
            }
        }
        self.compare_split_handle = Some(iced_image::Handle::from_rgba(aw, ah, out));
    }

    pub fn reload_active_previews(&mut self) -> Task<ImageMessage> {
        let Some(tool) = self.active_tool else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        let show_result = ((tool == ToolId::Combine && self.combine_show_preview)
            || matches!(tool, ToolId::RemoveBg | ToolId::Upscale | ToolId::UrlToImage)
            || (tool == ToolId::Base64 && self.b64_mode == "Decode"))
            && self
                .results
                .first()
                .map(|r| PathBuf::from(&r.path))
                .is_some_and(|p| p.is_file() && is_previewable_raster_path(&p));
        if show_result {
            if let Some(pp) = self.results.first().map(|r| PathBuf::from(&r.path)) {
                let session = self.tool_session_seq;
                tasks.push(Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let img = image_tools::load_image_oriented(&pp)?;
                            Ok(make_preview(&img, 760))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (session, res)
                    },
                    |(session, res)| ImageMessage::ResultPreviewLoaded { session, res },
                ));
            }
        } else if tool == ToolId::QrCode || !self.files.is_empty() {
            tasks.push(self.run_tool_loaders(tool));
        }
        if tool == ToolId::Compare && self.files.is_empty() {
            if let Some(b_path) = self.second_file.clone() {
                tasks.push(self.load_second_preview(b_path));
            }
        }
        if tool == ToolId::Watermark && self.cached_wm_logo.is_none() {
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
        Task::batch(tasks)
    }

    pub fn release_memory(&mut self) {
        self.preview_in_flight = false;
        self.preview_dirty = false;
        self.cached_working = None;
        self.color_full_rgba = None;
        self.cached_wm_logo = None;
        self.preview_handle = None;
        self.second_handle = None;
        self.compare_a_working = None;
        self.compare_b_working = None;
        self.compare_b_fitted = None;
        self.compare_b_overlay_handle = None;
        self.compare_split_handle = None;
        self.compare_diff = None;
        self.compare_similarity = None;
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

    pub fn on_tool_install_progress(&mut self, name: String, progress: f32, stage: String) {
        if self.ai_installing.as_deref() == Some(name.as_str()) {
            self.ai_install_progress = progress;
            self.ai_install_stage = stage;
        }
    }

    pub fn handle_file_dropped(&mut self, path: PathBuf) -> Task<ImageMessage> {
        if self.active_tool.is_none() {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let target = match ext.as_str() {
                "pdf" => ToolId::PdfToImages,
                "gif" => ToolId::GifCompress,
                "svg" => ToolId::SvgCompress,
                "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "flv" | "wmv" => ToolId::GifMaker,
                _ => ToolId::Compress,
            };
            if !file_matches_tool(target, &path) {
                self.error = Some("Selected file type is not supported by Image tools".into());
                return Task::none();
            }
            self.active_tool = Some(target);
            self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
            self.preview_seq = self.preview_seq.wrapping_add(1);
            self.files.clear();
            self.exif_rows.clear();
            self.results.clear();
            self.text_output.clear();
            self.pdf_page_count = None;
            self.cached_working = None;
            self.preview_handle = None;
            self.orig_size = (0, 0);
            self.preview_size = (0, 0);
            self.second_file = None;
            self.second_handle = None;
            self.second_orig_size = (0, 0);
            self.second_size = (0, 0);
            self.compare_a_working = None;
            self.compare_b_working = None;
            self.compare_b_fitted = None;
            self.compare_b_overlay_handle = None;
            self.compare_split_handle = None;
            self.compare_diff = None;
            self.compare_similarity = None;
            self.color_full_rgba = None;
            self.redact_boxes.clear();
            self.picked_point = None;
            self.picked_color = None;
            self.palette.clear();
            self.error = None;
            self.combine_show_preview = false;
            self.opt_format = default_format_for_tool(target).into();
        }
        self.ingest_files(vec![path])
    }

    pub fn output_dir(&self) -> PathBuf {
        PathBuf::from(hustfy_lib::state::lock_unpoison(&self.core.config).download_dir.clone())
    }

    fn tool_accepts_multiple(id: ToolId) -> bool {
        matches!(
            id,
            ToolId::Compress
                | ToolId::JpgSizeReducer
                | ToolId::SvgCompress
                | ToolId::ExifMetadata
                | ToolId::Resize
                | ToolId::RotateFlip
                | ToolId::Combine
                | ToolId::Watermark
                | ToolId::DateStamp
                | ToolId::ImagesToPdf
                | ToolId::GifMaker
        )
    }

    fn load_second_preview(&mut self, p: PathBuf) -> Task<ImageMessage> {
        self.second_file = Some(p.clone());
        self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
        let seq = self.second_preview_seq;
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    let img = image_tools::load_image_oriented(&p)?;
                    Ok(make_preview(&img, 760))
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
            .filter(|p| file_matches_tool(tool, p))
            .collect();
        if filtered.is_empty() {
            self.error = Some("Selected file type is not supported by this tool".into());
            return Task::none();
        }
        if tool == ToolId::Compare {
            self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
            self.error = None;
            self.results.clear();
            self.compare_diff = None;
            self.compare_similarity = None;
            if filtered.len() >= 2 {
                self.files = vec![filtered[0].clone()];
                let b_path = filtered[1].clone();
                self.preview_in_flight = false;
                self.preview_dirty = false;
                let load_b = self.load_second_preview(b_path);
                let load_a = self.run_tool_loaders(tool);
                return Task::batch([load_a, load_b]);
            }
            if self.files.len() == 1 && self.second_file.is_none() && filtered[0] != self.files[0] {
                let b_path = filtered[0].clone();
                let load_b = self.load_second_preview(b_path);
                return Task::batch([load_b, self.refresh_compare_diff()]);
            }
            self.files = vec![filtered[0].clone()];
            self.preview_in_flight = false;
            self.preview_dirty = false;
            return self.run_tool_loaders(tool);
        }
        if Self::tool_accepts_multiple(tool) {
            for p in filtered {
                if !self.files.iter().any(|x| x == &p) {
                    self.files.push(p);
                }
            }
        } else {
            self.files = vec![filtered[0].clone()];
        }
        self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
        self.combine_show_preview = false;
        self.error = None;
        self.results.clear();
        self.text_output.clear();
        self.color_full_rgba = None;
        self.redact_boxes.clear();
        self.picked_point = None;
        self.picked_color = None;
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
        let Some(first) = self.files.first().cloned() else {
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
        }
        if tool == ToolId::Base64 && self.b64_mode == "Encode" {
            let f = first.clone();
            let fmt = parse_b64_fmt(&self.b64_fmt);
            tasks.push(Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || utilities::encode_image_base64(&f, fmt))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::TextOutputReady { session, res },
            ));
        }
        if matches!(tool, ToolId::PdfToImages | ToolId::ExtractPdfImages) {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            let seq = self.preview_seq;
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
        if !matches!(
            tool,
            ToolId::SvgCompress | ToolId::UrlToImage | ToolId::GifMaker | ToolId::ImagesToPdf
        ) && !(tool == ToolId::Combine && !self.combine_show_preview)
            && !(tool == ToolId::Base64 && self.b64_mode == "Decode")
        {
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
                        let pal = utilities::extract_dominant_palette(&img, 8);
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
                if self.second_handle.is_none() {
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
        self.preview_seq = self.preview_seq.wrapping_add(1);
        let seq = self.preview_seq;
        self.preview_in_flight = true;
        self.preview_dirty = false;
        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    utilities::render_qr_preview(&content, &fg, &bg)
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
        let Some(first) = self.files.first().cloned() else {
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

        // Decode + downscale once per file; subsequent slider tweaks operate purely in RAM.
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
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let base = image_tools::load_image_oriented(&f_load)?;
                        let ow = base.width();
                        let oh = base.height();
                        let working = if ow > 760 || oh > 760 {
                            base.resize(760, 760, image::imageops::FilterType::Triangle)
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

        // Coalesce rapid slider drags so at most one render thread runs at a time.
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
        let duotone = duotone_stops(&self.tone_duotone);
        let straighten_angle = self.straighten_angle;
        let straighten_crop = self.straighten_auto_crop;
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
        let wm_logo_img = wm_logo
            .as_ref()
            .and_then(|lp| {
                self.cached_wm_logo
                    .as_ref()
                    .filter(|(p, _)| p == lp)
                    .map(|(_, im)| Arc::clone(im))
            });
        let wm_opacity = self.wm_opacity;
        let wm_scale = self.wm_scale;
        let wm_pos = parse_pos(&self.wm_pos);
        let wm_color = image_tools::parse_hex_color(&self.wm_color, [255, 255, 255]);
        let add_text_val = self.add_text_val.clone();
        let add_text_size = self.add_text_size;
        let add_text_x = self.add_text_x;
        let add_text_y = self.add_text_y;
        let add_text_backdrop = self.add_text_backdrop;
        let date_custom = self.date_custom.clone();
        let date_style = if self.date_style == "Clean Minimal" {
            DateStampStyle::CleanMinimal
        } else {
            DateStampStyle::Film90s
        };
        let pixel_block = self.pixel_block;
        let pixel_colors = self.pixel_colors as usize;

        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || -> Result<PreviewBitmap, String> {
                    let working = working_arc.as_ref();
                    let rendered = match tool {
                        ToolId::ContrastDuotone => edit::apply_contrast_duotone_img(
                            working, brightness, contrast, saturation, duotone,
                        ),
                        ToolId::Straighten => {
                            geometry::apply_straighten_img(working, straighten_angle, straighten_crop)
                        }
                        ToolId::RotateFlip => {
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
                            im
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
                                working,
                                p_pad,
                                p_rad,
                                beautify_shadow,
                                beautify_dots,
                                beautify_bg,
                                scale,
                            )
                        }
                        ToolId::Watermark => {
                            let mode = if wm_kind == "Logo" {
                                if let Some(arc_im) = wm_logo_img {
                                    WatermarkMode::LogoImage(arc_im)
                                } else if let Some(lp) = wm_logo {
                                    WatermarkMode::Logo(lp)
                                } else {
                                    return Ok(make_preview(working, 760));
                                }
                            } else {
                                WatermarkMode::Text(wm_text)
                            };
                            edit::apply_watermark_img(working, &mode, wm_opacity, wm_scale, wm_pos, wm_color)?
                        }
                        ToolId::AddText => {
                            let scaled_px = (add_text_size * (working.width() as f32 / orig_w.max(1) as f32)).max(4.0);
                            edit::apply_add_text_img(
                                working,
                                &add_text_val,
                                scaled_px,
                                wm_color,
                                add_text_x,
                                add_text_y,
                                add_text_backdrop,
                            )
                        }
                        ToolId::DateStamp => {
                            let custom = (!date_custom.trim().is_empty()).then_some(date_custom.as_str());
                            edit::apply_date_stamp_img(working, Some(&first), custom, date_style, wm_pos)
                        }
                        ToolId::PixelArt => {
                            let scale = working.width() as f32 / orig_w.max(1) as f32;
                            let p_block = ((pixel_block as f32 * scale).round() as u32).max(2);
                            let (small, sw, sh) = edit::apply_pixel_art_img(
                                working,
                                p_block,
                                pixel_colors,
                            );
                            image::DynamicImage::ImageRgba8(small).resize_exact(
                                sw * p_block,
                                sh * p_block,
                                image::imageops::FilterType::Nearest,
                            )
                        }
                        _ => working.clone(),
                    };
                    let mut p = make_preview(&rendered, 760);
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
                    Ok(utilities::compare_images_diff(&ia, &ib))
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
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
                self.busy = false;
                self.active_tool = Some(id);
                self.error = None;
                self.results.clear();
                self.text_output.clear();
                self.exif_rows.clear();
                self.preview_handle = None;
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.color_full_rgba = None;
                self.compare_a_working = None;
                self.compare_b_working = None;
                self.compare_b_fitted = None;
                self.compare_b_overlay_handle = None;
                self.compare_split_handle = None;
                self.compare_diff = None;
                self.compare_similarity = None;
                self.combine_show_preview = false;
                self.pdf_page_count = None;
                if id == ToolId::DateStamp && self.wm_pos == WatermarkPos::Tiled.label() {
                    self.wm_pos = WatermarkPos::BottomRight.label().into();
                }
                self.opt_format = default_format_for_tool(id).into();
                self.files.retain(|p| file_matches_tool(id, p));
                if !Self::tool_accepts_multiple(id) && self.files.len() > 1 {
                    self.files.truncate(1);
                }
                if self.files.is_empty() {
                    self.cached_working = None;
                    self.picked_point = None;
                    self.picked_color = None;
                    self.palette.clear();
                    self.orig_size = (0, 0);
                    self.preview_size = (0, 0);
                }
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
                if id == ToolId::Ocr {
                    tasks.push(Task::perform(
                        async {
                            tokio::task::spawn_blocking(ai_ocr::list_windows_ocr_languages)
                                .await
                                .unwrap_or_else(|_| vec!["en-US".into()])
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
                                ai_ocr::is_upscale_ready(&data_dir),
                            )
                        },
                        |(rembg, upscale)| ImageMessage::AiStatusChecked { rembg, upscale },
                    ));
                }
                if id == ToolId::QrCode || !self.files.is_empty() {
                    tasks.push(self.run_tool_loaders(id));
                }
                Task::batch(tasks)
            }
            ImageMessage::BackToHub => {
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
                self.busy = false;
                self.active_tool = None;
                self.error = None;
                self.results.clear();
                self.combine_show_preview = false;
                self.release_memory();
                Task::none()
            }

            ImageMessage::PickFiles => {
                let tool = self.active_tool.unwrap_or(ToolId::Compress);
                let multi = Self::tool_accepts_multiple(tool);
                Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new();
                        let dialog = match tool {
                            ToolId::PdfToImages | ToolId::ExtractPdfImages => {
                                dialog.add_filter("PDF", &["pdf"])
                            }
                            ToolId::SvgCompress => dialog.add_filter("SVG", &["svg"]),
                            ToolId::GifCompress | ToolId::GifFrameExtractor => {
                                dialog.add_filter("GIF", &["gif"])
                            }
                            ToolId::GifMaker => dialog.add_filter(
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
            ImageMessage::PickFirstCompareFile => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter(
                            "Images",
                            &[
                                "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif", "ico",
                                "avif", "heic", "heif", "svg", "qoi", "tga",
                            ],
                        )
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                ImageMessage::FirstComparePicked,
            ),
            ImageMessage::PickSecondFile => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter(
                            "Images",
                            &[
                                "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif", "ico",
                                "avif", "heic", "heif", "svg", "qoi", "tga",
                            ],
                        )
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                ImageMessage::SecondFilePicked,
            ),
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
            ImageMessage::FilesPicked(paths) => self.ingest_files(paths),
            ImageMessage::FirstComparePicked(Some(p)) => {
                if !file_matches_tool(ToolId::Compare, &p) {
                    self.error = Some("Selected file type is not supported by this tool".into());
                    return Task::none();
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.error = None;
                self.results.clear();
                self.compare_diff = None;
                self.compare_similarity = None;
                self.files = vec![p];
                self.preview_in_flight = false;
                self.preview_dirty = false;
                self.run_tool_loaders(ToolId::Compare)
            }
            ImageMessage::FirstComparePicked(None) => Task::none(),
            ImageMessage::SecondFilePicked(Some(p)) => {
                if !file_matches_tool(ToolId::Compare, &p) {
                    self.error = Some("Selected file type is not supported by this tool".into());
                    return Task::none();
                }
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.error = None;
                self.results.clear();
                self.compare_diff = None;
                self.compare_similarity = None;
                let load_b = self.load_second_preview(p);
                if self.files.is_empty() {
                    load_b
                } else {
                    Task::batch([load_b, self.refresh_compare_diff()])
                }
            }
            ImageMessage::SecondFilePicked(None) => Task::none(),
            ImageMessage::LogoFilePicked(opt) => {
                self.error = None;
                self.logo_file = opt.clone();
                self.cached_wm_logo = None;
                if let Some(lp) = opt {
                    return Task::perform(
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
                    );
                }
                self.refresh_preview()
            }
            ImageMessage::WmLogoLoaded { path, res } => {
                if self.active_tool == Some(ToolId::Watermark)
                    && self.logo_file.as_ref() == Some(&path)
                {
                    match res {
                        Ok(im) => {
                            self.error = None;
                            self.cached_wm_logo = Some((path, im));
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
            ImageMessage::MoveFileUp(idx) => {
                if idx > 0 && idx < self.files.len() {
                    self.files.swap(idx, idx - 1);
                    self.combine_show_preview = false;
                }
                Task::none()
            }
            ImageMessage::MoveFileDown(idx) => {
                if idx + 1 < self.files.len() {
                    self.files.swap(idx, idx + 1);
                    self.combine_show_preview = false;
                }
                Task::none()
            }
            ImageMessage::RemoveFile(idx) => {
                if idx < self.files.len() {
                    self.files.remove(idx);
                }
                self.combine_show_preview = false;
                if self.files.is_empty() {
                    self.preview_seq = self.preview_seq.wrapping_add(1);
                    self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                    self.preview_handle = None;
                    self.cached_working = None;
                    self.orig_size = (0, 0);
                    self.preview_size = (0, 0);
                    self.color_full_rgba = None;
                    self.picked_point = None;
                    self.picked_color = None;
                    self.palette.clear();
                    self.compare_a_working = None;
                    self.compare_b_fitted = None;
                    self.compare_b_overlay_handle = None;
                    self.compare_split_handle = None;
                    self.compare_diff = None;
                    self.compare_similarity = None;
                    self.results.clear();
                    self.exif_rows.clear();
                    self.text_output.clear();
                    self.redact_boxes.clear();
                    self.pdf_page_count = None;
                    self.error = None;
                    return Task::none();
                }
                if matches!(
                    self.active_tool,
                    Some(ToolId::Combine | ToolId::GifMaker | ToolId::ImagesToPdf)
                ) {
                    return Task::none();
                }
                self.refresh_preview()
            }
            ImageMessage::ClearFiles => {
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                self.preview_seq = self.preview_seq.wrapping_add(1);
                self.second_preview_seq = self.second_preview_seq.wrapping_add(1);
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
                self.text_output.clear();
                self.redact_boxes.clear();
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
                                self.preview_handle = Some(iced_image::Handle::from_rgba(pw, ph, raw));
                                self.compare_a_working = Some(Arc::clone(&img));
                                self.cached_working = Some((path, img, ow, oh));
                                self.rebuild_compare_buffers();
                                return Task::none();
                            }
                            self.sync_crop_inputs();
                            self.cached_working = Some((path, img, ow, oh));
                            return self.refresh_preview();
                        }
                        Err(e) => {
                            self.preview_handle = None;
                            self.cached_working = None;
                            self.orig_size = (0, 0);
                            self.preview_size = (0, 0);
                            if self.active_tool == Some(ToolId::Compare) {
                                self.compare_a_working = None;
                                self.compare_b_fitted = None;
                                self.compare_b_overlay_handle = None;
                                self.compare_split_handle = None;
                                self.compare_diff = None;
                                self.compare_similarity = None;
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
                                bmp.width,
                                bmp.height,
                                bmp.rgba,
                            ));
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
                                bmp.width,
                                bmp.height,
                                bmp.rgba,
                            ));
                        }
                        Err(e) => {
                            let suppress = self.active_tool == Some(ToolId::ExtractPdfImages)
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
                                bmp.width,
                                bmp.height,
                                bmp.rgba,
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
                if session != self.tool_session_seq || self.active_tool == Some(ToolId::Crop) {
                    return Task::none();
                }
                if let Ok(bmp) = res {
                    self.preview_size = (bmp.width, bmp.height);
                    self.orig_size = (bmp.orig_width, bmp.orig_height);
                    self.preview_handle = Some(iced_image::Handle::from_rgba(
                        bmp.width,
                        bmp.height,
                        bmp.rgba,
                    ));
                }
                Task::none()
            }
            ImageMessage::SecondPreviewLoaded { seq, res } => {
                if seq == self.second_preview_seq {
                    match res {
                        Ok(bmp) => {
                            self.second_size = (bmp.width, bmp.height);
                            self.second_orig_size = (bmp.orig_width, bmp.orig_height);
                            if let Some(rgba) =
                                image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.rgba.clone())
                            {
                                self.compare_b_working =
                                    Some(Arc::new(image::DynamicImage::ImageRgba8(rgba)));
                            }
                            self.second_handle = Some(iced_image::Handle::from_rgba(
                                bmp.width,
                                bmp.height,
                                bmp.rgba,
                            ));
                            self.rebuild_compare_buffers();
                        }
                        Err(e) => {
                            self.second_handle = None;
                            self.second_orig_size = (0, 0);
                            self.second_size = (0, 0);
                            self.compare_b_working = None;
                            self.compare_b_fitted = None;
                            self.compare_b_overlay_handle = None;
                            self.compare_split_handle = None;
                            self.compare_diff = None;
                            self.compare_similarity = None;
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
                    Ok((bmp, sim)) => {
                        self.compare_similarity = Some(sim);
                        self.compare_diff = Some((
                            iced_image::Handle::from_rgba(bmp.width, bmp.height, bmp.rgba),
                            bmp.width,
                            bmp.height,
                        ));
                    }
                    Err(e) => {
                        self.compare_diff = None;
                        self.compare_similarity = None;
                        self.error = Some(e);
                    }
                }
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
                CanvasEvent::ColorPicked(pt) => {
                    self.picked_point = Some(pt);
                    if let Some(first) = self.files.first() {
                        if let Some((_, full_img)) = self
                            .color_full_rgba
                            .as_ref()
                            .filter(|(p, _)| p == first)
                        {
                            self.picked_color =
                                Some(utilities::sample_color_at(full_img.as_ref(), pt[0], pt[1]));
                            return Task::none();
                        }
                        if let Some((_, working, _, _)) = self
                            .cached_working
                            .as_ref()
                            .filter(|(p, _, _, _)| p == first)
                        {
                            self.picked_color =
                                Some(utilities::sample_color_at(working.as_ref(), pt[0], pt[1]));
                            return Task::none();
                        }
                        let f = first.clone();
                        let session = self.tool_session_seq;
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    let img = image_tools::load_image_oriented(&f)?;
                                    let c = utilities::sample_color_at(&img, pt[0], pt[1]);
                                    let p = utilities::extract_dominant_palette(&img, 8);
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
                CanvasEvent::CompareSplitChanged(v) => {
                    self.compare_split = v.clamp(0.0, 1.0);
                    self.rebuild_compare_split();
                    Task::none()
                }
            },

            // Optimize
            ImageMessage::QualityChanged(v) => {
                self.opt_quality = v;
                Task::none()
            }
            ImageMessage::FormatChanged(s) => {
                self.opt_format = s;
                Task::none()
            }
            ImageMessage::TargetKbChanged(s) => {
                self.opt_target_kb = s;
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
                Task::batch([
                    clipboard::write(s),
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
                }
                Task::none()
            }

            // Geometry
            ImageMessage::ResizeWChanged(s) => {
                self.resize_w = s;
                Task::none()
            }
            ImageMessage::ResizeHChanged(s) => {
                self.resize_h = s;
                Task::none()
            }
            ImageMessage::ResizePctChanged(s) => {
                self.resize_pct = s;
                Task::none()
            }
            ImageMessage::ResizePreset(preset) => {
                match preset {
                    "50%" => {
                        self.resize_pct = "50".into();
                        self.resize_w.clear();
                        self.resize_h.clear();
                    }
                    "1920x1080" => {
                        self.resize_pct.clear();
                        self.resize_w = "1920".into();
                        self.resize_h = "1080".into();
                    }
                    "1280x720" => {
                        self.resize_pct.clear();
                        self.resize_w = "1280".into();
                        self.resize_h = "720".into();
                    }
                    "1080x1080" => {
                        self.resize_pct.clear();
                        self.resize_w = "1080".into();
                        self.resize_h = "1080".into();
                    }
                    "1080x1920" => {
                        self.resize_pct.clear();
                        self.resize_w = "1080".into();
                        self.resize_h = "1920".into();
                    }
                    _ => {}
                }
                Task::none()
            }
            ImageMessage::KeepAspectToggled(b) => {
                self.resize_keep_aspect = b;
                Task::none()
            }
            ImageMessage::CropAspectChanged(s) => {
                self.crop_aspect = s;
                if let Some(ratio) = self.crop_aspect_ratio() {
                    let (ow, oh) = self.orig_size;
                    self.crop_rect = image_canvas::snap_crop_to_aspect(self.crop_rect, ratio, ow.max(1), oh.max(1));
                }
                self.sync_crop_inputs();
                Task::none()
            }
            ImageMessage::CropCircleToggled(b) => {
                self.crop_circle = b;
                if b {
                    self.crop_aspect = "1:1".into();
                    let (ow, oh) = self.orig_size;
                    self.crop_rect = image_canvas::snap_crop_to_aspect(self.crop_rect, 1.0, ow.max(1), oh.max(1));
                }
                self.sync_crop_inputs();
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
                            self.crop_rect = [x / iw, y / ih, (nw / iw).min(1.0), (nh / ih).min(1.0)];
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
                            self.crop_rect = [x / iw, y / ih, (nw / iw).min(1.0), (nh / ih).min(1.0)];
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
                    self.crop_rect = image_canvas::snap_crop_to_aspect([0.0, 0.0, 1.0, 1.0], ratio, ow.max(1), oh.max(1));
                } else {
                    self.crop_rect = [0.0, 0.0, 1.0, 1.0];
                }
                self.sync_crop_inputs();
                Task::none()
            }
            ImageMessage::RotateDegSet(d) => {
                self.rotate_deg = ((d % 360) + 360) % 360;
                self.refresh_preview()
            }
            ImageMessage::FlipHToggled(b) => {
                self.flip_h = b;
                self.refresh_preview()
            }
            ImageMessage::FlipVToggled(b) => {
                self.flip_v = b;
                self.refresh_preview()
            }
            ImageMessage::StraightenAngleChanged(v) => {
                self.straighten_angle = v;
                self.refresh_preview()
            }
            ImageMessage::StraightenAutoCropToggled(b) => {
                self.straighten_auto_crop = b;
                self.refresh_preview()
            }
            ImageMessage::SplitRowsChanged(v) => {
                self.split_rows = v.clamp(1, 6);
                Task::none()
            }
            ImageMessage::SplitColsChanged(v) => {
                self.split_cols = v.clamp(1, 6);
                Task::none()
            }
            ImageMessage::CombineModeChanged(s) => {
                self.combine_mode = s;
                self.combine_show_preview = false;
                Task::none()
            }
            ImageMessage::CombineColsChanged(s) => {
                self.combine_cols = s;
                self.combine_show_preview = false;
                Task::none()
            }
            ImageMessage::CombineSpacingChanged(s) => {
                self.combine_spacing = s;
                self.combine_show_preview = false;
                Task::none()
            }

            // Edit
            ImageMessage::WatermarkKindChanged(s) => {
                self.wm_scale = if s == "Logo" {
                    self.wm_scale.clamp(5.0, 60.0)
                } else {
                    self.wm_scale.clamp(2.0, 30.0)
                };
                self.wm_kind = s;
                self.refresh_preview()
            }
            ImageMessage::WatermarkTextChanged(s) => {
                self.wm_text = s;
                self.refresh_preview()
            }
            ImageMessage::WatermarkOpacityChanged(v) => {
                self.wm_opacity = v;
                self.refresh_preview()
            }
            ImageMessage::WatermarkScaleChanged(v) => {
                self.wm_scale = v;
                self.refresh_preview()
            }
            ImageMessage::WatermarkPosChanged(s) => {
                self.wm_pos = s;
                self.refresh_preview()
            }
            ImageMessage::WatermarkColorChanged(s) => {
                self.wm_color = s;
                self.refresh_preview()
            }
            ImageMessage::AddTextValueChanged(s) => {
                self.add_text_val = s;
                self.refresh_preview()
            }
            ImageMessage::AddTextSizeChanged(v) => {
                self.add_text_size = v;
                self.refresh_preview()
            }
            ImageMessage::AddTextXChanged(v) => {
                self.add_text_x = v;
                self.refresh_preview()
            }
            ImageMessage::AddTextYChanged(v) => {
                self.add_text_y = v;
                self.refresh_preview()
            }
            ImageMessage::AddTextBackdropToggled(b) => {
                self.add_text_backdrop = b;
                self.refresh_preview()
            }
            ImageMessage::DateCustomChanged(s) => {
                self.date_custom = s;
                self.refresh_preview()
            }
            ImageMessage::DateStyleChanged(s) => {
                self.date_style = s;
                self.refresh_preview()
            }
            ImageMessage::BrightnessChanged(v) => {
                self.tone_brightness = v;
                self.refresh_preview()
            }
            ImageMessage::ContrastChanged(v) => {
                self.tone_contrast = v;
                self.refresh_preview()
            }
            ImageMessage::SaturationChanged(v) => {
                self.tone_saturation = v;
                self.refresh_preview()
            }
            ImageMessage::DuotoneChanged(s) => {
                self.tone_duotone = s;
                self.refresh_preview()
            }
            ImageMessage::ResetTone => {
                self.tone_brightness = 0.0;
                self.tone_contrast = 0.0;
                self.tone_saturation = 0.0;
                self.tone_duotone = "None".into();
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
                self.refresh_preview()
            }
            ImageMessage::ClearRedact => {
                self.redact_boxes.clear();
                self.refresh_preview()
            }
            ImageMessage::BeautifyPadChanged(v) => {
                self.beautify_pad = v;
                self.refresh_preview()
            }
            ImageMessage::BeautifyRadiusChanged(v) => {
                self.beautify_radius = v;
                self.refresh_preview()
            }
            ImageMessage::BeautifyShadowToggled(b) => {
                self.beautify_shadow = b;
                self.refresh_preview()
            }
            ImageMessage::BeautifyDotsToggled(b) => {
                self.beautify_dots = b;
                self.refresh_preview()
            }
            ImageMessage::BeautifyBgChanged(s) => {
                self.beautify_bg = s;
                self.refresh_preview()
            }
            ImageMessage::PixelBlockChanged(v) => {
                self.pixel_block = v;
                self.refresh_preview()
            }
            ImageMessage::PixelColorsChanged(v) => {
                self.pixel_colors = v;
                self.refresh_preview()
            }
            ImageMessage::PixelSvgToggled(b) => {
                self.pixel_svg = b;
                Task::none()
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
            ImageMessage::Base64ModeChanged(s) => {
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
                    if let Some(first) = self.files.first().cloned() {
                        let fmt = parse_b64_fmt(&self.b64_fmt);
                        let session = self.tool_session_seq;
                        let enc = Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    utilities::encode_image_base64(&first, fmt)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                (session, res)
                            },
                            |(session, res)| ImageMessage::TextOutputReady { session, res },
                        );
                        return Task::batch([enc, self.refresh_preview()]);
                    }
                }
                Task::none()
            }
            ImageMessage::Base64FormatChanged(s) => {
                self.b64_fmt = s;
                self.tool_session_seq = self.tool_session_seq.wrapping_add(1);
                if let Some(first) = self.files.first().cloned() {
                    if self.b64_mode == "Encode" {
                        let fmt = parse_b64_fmt(&self.b64_fmt);
                        let session = self.tool_session_seq;
                        return Task::perform(
                            async move {
                                let res = tokio::task::spawn_blocking(move || {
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
            ImageMessage::FaviconPackToggled(b) => {
                self.favicon_pack = b;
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
                                c
                            };
                            self.color_full_rgba = Some((path, img));
                            self.picked_color = Some(sample);
                            self.palette = pal;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Task::none()
            }
            ImageMessage::SvgColorModeToggled(b) => {
                self.svg_color_mode = b;
                Task::none()
            }
            ImageMessage::SvgDetailChanged(v) => {
                self.svg_detail = v;
                Task::none()
            }
            ImageMessage::UrlInputChanged(s) => {
                self.url_input = s;
                Task::none()
            }
            ImageMessage::PasteUrl => clipboard::read().map(ImageMessage::UrlPasted),
            ImageMessage::UrlPasted(opt) => {
                if let Some(txt) = opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    self.url_input = txt;
                }
                Task::none()
            }
            ImageMessage::PasteBase64 => clipboard::read().map(ImageMessage::Base64Pasted),
            ImageMessage::Base64Pasted(opt) => {
                if let Some(txt) = opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    self.b64_input = txt;
                }
                Task::none()
            }
            ImageMessage::UrlWChanged(s) => {
                self.url_w = s;
                Task::none()
            }
            ImageMessage::UrlHChanged(s) => {
                self.url_h = s;
                Task::none()
            }
            ImageMessage::UrlFullPageToggled(b) => {
                self.url_full_page = b;
                Task::none()
            }

            // AI & OCR
            ImageMessage::OcrLangChanged(s) => {
                self.ocr_lang = s;
                Task::none()
            }
            ImageMessage::OcrLangsLoaded(langs) => {
                let mut list = vec!["auto".to_string()];
                for l in langs {
                    if !list.contains(&l) {
                        list.push(l);
                    }
                }
                self.ocr_langs = list;
                Task::none()
            }
            ImageMessage::AiStatusChecked { rembg, upscale } => {
                self.rembg_ready = rembg;
                self.upscale_ready = upscale;
                Task::none()
            }
            ImageMessage::InstallAiModel(which) => {
                if self.ai_installing.is_some() {
                    return Task::none();
                }
                self.ai_installing = Some(which.clone());
                self.ai_install_progress = 0.0;
                self.ai_install_stage = "Starting download...".into();
                self.error = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        if which == "Remove Background" {
                            ai_ocr::install_ai_rembg(core).await
                        } else {
                            ai_ocr::install_ai_upscale(core).await
                        }
                    },
                    ImageMessage::AiModelInstalled,
                )
            }
            ImageMessage::AiModelInstalled(res) => {
                self.ai_installing = None;
                self.ai_install_progress = 0.0;
                self.ai_install_stage.clear();
                self.rembg_ready = ai_ocr::is_rembg_ready(&self.core.app_data_dir);
                self.upscale_ready = ai_ocr::is_upscale_ready(&self.core.app_data_dir);
                if let Err(e) = res {
                    self.error = Some(e);
                }
                Task::none()
            }
            ImageMessage::RemoveBgSolidToggled(b) => {
                self.rembg_solid = b;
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
            ImageMessage::UpscaleAnimeToggled(b) => {
                self.upscale_anime = b;
                Task::none()
            }

            ImageMessage::Run => self.run_tool_override(None),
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
                                    Ok(make_preview(&img, 760))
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
                match res {
                    Ok((items, errs)) => {
                        self.error = (!errs.is_empty()).then(|| errs.join("\n"));
                        if self.active_tool == Some(ToolId::Combine) && !items.is_empty() {
                            self.combine_show_preview = true;
                        }
                        let preview_path = if matches!(
                            self.active_tool,
                            Some(
                                ToolId::RemoveBg
                                    | ToolId::Upscale
                                    | ToolId::UrlToImage
                                    | ToolId::Combine
                            )
                        ) || (self.active_tool == Some(ToolId::Base64)
                            && self.b64_mode == "Decode")
                        {
                            items
                                .first()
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
                                        Ok(make_preview(&img, 760))
                                    })
                                    .await
                                    .unwrap_or_else(|e| Err(e.to_string()));
                                    (session, res)
                                },
                                |(session, res)| ImageMessage::ResultPreviewLoaded { session, res },
                            );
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
                match res {
                    Ok(txt) => {
                        if self.active_tool == Some(ToolId::Ocr) && txt.trim().is_empty() {
                            self.error = Some("No text detected in this image.".into());
                            self.text_output.clear();
                        } else {
                            self.error = None;
                            self.text_output = txt;
                        }
                    }
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
            ImageMessage::SaveOcrTxt => {
                if self.text_output.trim().is_empty() {
                    return Task::none();
                }
                let out_dir = self.output_dir();
                let stem = self
                    .files
                    .first()
                    .map(|p| image_tools::source_stem(p))
                    .unwrap_or_else(|| "ocr".into());
                let path = image_tools::image_output_path(&out_dir, &stem, "ocr", "txt");
                if let Err(e) = std::fs::create_dir_all(&out_dir).and_then(|_| std::fs::write(&path, self.text_output.as_bytes())) {
                    self.error = Some(e.to_string());
                } else {
                    self.results = vec![ToolResultSummary {
                        title: path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("ocr.txt")
                            .into(),
                        detail: "Saved UTF-8 text".into(),
                        path: path.to_string_lossy().to_string(),
                    }];
                }
                Task::none()
            }
            ImageMessage::OpenPath(p) => {
                if !std::path::Path::new(&p).exists() {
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
        if self.busy {
            return Task::none();
        }
        let files = self.files.clone();
        let out_dir = self.output_dir();
        let data_dir = self.core.app_data_dir.clone();

        if !matches!(tool, ToolId::QrCode | ToolId::UrlToImage)
            && !(tool == ToolId::Base64 && self.b64_mode == "Decode")
            && files.is_empty()
        {
            self.error = Some("Select at least one file first".into());
            return Task::none();
        }

        self.busy = true;
        self.error = None;
        self.results.clear();
        let session = self.tool_session_seq;

        if tool == ToolId::Ocr {
            let first = files[0].clone();
            let lang = (self.ocr_lang != "auto").then(|| self.ocr_lang.clone());
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || {
                        ai_ocr::run_windows_ocr(&first, lang.as_deref())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::TextOutputReady { session, res },
            );
        }

        if tool == ToolId::Base64 && self.b64_mode == "Encode" {
            let first = files[0].clone();
            let fmt = parse_b64_fmt(&self.b64_fmt);
            return Task::perform(
                async move {
                    let res = tokio::task::spawn_blocking(move || utilities::encode_image_base64(&first, fmt))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    (session, res)
                },
                |(session, res)| ImageMessage::TextOutputReady { session, res },
            );
        }

        let opt_q = self.opt_quality;
        let opt_fmt = self.opt_format.clone();
        let target_kb = parse_u32(&self.opt_target_kb).unwrap_or(200);
        let gif_colors = self.gif_colors.parse::<u16>().unwrap_or(128);
        let gif_scale = self.gif_scale;

        let resize_w = parse_u32(&self.resize_w);
        let resize_h = parse_u32(&self.resize_h);
        let resize_pct = self.resize_pct.trim().parse::<f32>().ok().filter(|v| *v > 0.0);
        let keep_aspect = self.resize_keep_aspect;
        let crop_rect = self.crop_rect;
        let crop_circle = self.crop_circle;
        let rotate_deg = self.rotate_deg;
        let flip_h = self.flip_h;
        let flip_v = self.flip_v;
        let straighten_angle = self.straighten_angle;
        let straighten_crop = self.straighten_auto_crop;
        let split_rows = self.split_rows;
        let split_cols = self.split_cols;
        let combine_layout = match self.combine_mode.as_str() {
            "Vertical" => CombineLayout::Vertical,
            "Grid" => CombineLayout::Grid(parse_u32(&self.combine_cols).unwrap_or(2)),
            _ => CombineLayout::Horizontal,
        };
        let combine_spacing = parse_u32(&self.combine_spacing).unwrap_or(12);

        let wm_kind = self.wm_kind.clone();
        let wm_text = self.wm_text.clone();
        let wm_logo = self.logo_file.clone();
        let wm_logo_img = wm_logo
            .as_ref()
            .and_then(|lp| {
                self.cached_wm_logo
                    .as_ref()
                    .filter(|(p, _)| p == lp)
                    .map(|(_, im)| Arc::clone(im))
            });
        let wm_opacity = self.wm_opacity;
        let wm_scale = self.wm_scale;
        let wm_pos = parse_pos(&self.wm_pos);
        let wm_color = image_tools::parse_hex_color(&self.wm_color, [255, 255, 255]);
        let add_text_val = self.add_text_val.clone();
        let add_text_size = self.add_text_size;
        let add_text_x = self.add_text_x;
        let add_text_y = self.add_text_y;
        let add_text_backdrop = self.add_text_backdrop;
        let date_custom = self.date_custom.clone();
        let date_style = if self.date_style == "Clean Minimal" {
            DateStampStyle::CleanMinimal
        } else {
            DateStampStyle::Film90s
        };
        let tone_b = self.tone_brightness;
        let tone_c = self.tone_contrast;
        let tone_s = self.tone_saturation;
        let tone_duo = duotone_stops(&self.tone_duotone);
        let redact_boxes = self.redact_boxes.clone();
        let beautify_pad = self.beautify_pad;
        let beautify_rad = self.beautify_radius;
        let beautify_shadow = self.beautify_shadow;
        let beautify_dots = self.beautify_dots;
        let beautify_bg = parse_beautify_bg(&self.beautify_bg);
        let pixel_block = self.pixel_block;
        let pixel_colors = self.pixel_colors as usize;
        let pixel_svg = self.pixel_svg;

        let pdf_mode = parse_pdf_mode(&self.pdf_page_mode);
        let pdf_margin = self
            .pdf_margin
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(24.0);
        let pdf_spec = self.pdf_pages_spec.clone();
        let pdf_dpi = self.pdf_dpi.parse::<u32>().unwrap_or(200);
        let pdf_zip = self.pdf_zip;
        let gif_fps = self.gif_fps;
        let gif_max_w = parse_u32(&self.gif_max_w).unwrap_or(640);

        let qr_text = self.qr_text.clone();
        let qr_fg = self.qr_fg.clone();
        let qr_bg = self.qr_bg.clone();
        let qr_size = parse_u32(&self.qr_size).unwrap_or(512);
        let b64_input = self.b64_input.clone();
        let favicon_pack = self.favicon_pack;
        let svg_color_mode = self.svg_color_mode;
        let svg_detail = self.svg_detail;
        let url_input = self.url_input.clone();
        let url_w = parse_u32(&self.url_w).unwrap_or(1280);
        let url_h = parse_u32(&self.url_h).unwrap_or(800);
        let url_full = self.url_full_page;

        let rembg_solid = self.rembg_solid;
        let rembg_hex = self.rembg_hex.clone();
        let upscale_scale = if self.upscale_scale == "2x" { 2u8 } else { 4u8 };
        let upscale_anime = self.upscale_anime;

        let single_ext = if opt_fmt == "original" || opt_fmt.is_empty() {
            "png".to_string()
        } else {
            opt_fmt.clone()
        };

        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(
                    move || -> Result<(Vec<ToolResultSummary>, Vec<String>), String> {
                        let mut out = Vec::new();
                        let mut errs = Vec::new();
                        let push_path =
                            |out: &mut Vec<ToolResultSummary>, p: PathBuf, detail: String| {
                                let title = p
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("output")
                                    .to_string();
                                out.push(ToolResultSummary {
                                    title,
                                    detail,
                                    path: p.to_string_lossy().to_string(),
                                });
                            };
                        let record_err = |errs: &mut Vec<String>, f: &PathBuf, e: String| {
                            let fname = f
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file");
                            errs.push(format!("{}: {}", fname, e));
                        };

                        match tool {
                            ToolId::Compress => {
                                for f in &files {
                                    match optimize::compress_image(f, &out_dir, Some(&opt_fmt), opt_q) {
                                        Ok(r) => {
                                            let pct = r.saved_percent();
                                            let saved = if pct > 0.0 && !r.detail.contains("no FFmpeg") {
                                                format!(
                                                    "{} → {} (-{:.0}%)",
                                                    fmt_bytes(r.original_bytes),
                                                    fmt_bytes(r.output_bytes),
                                                    pct
                                                )
                                            } else {
                                                format!(
                                                    "{} → {} ({})",
                                                    fmt_bytes(r.original_bytes),
                                                    fmt_bytes(r.output_bytes),
                                                    r.detail
                                                )
                                            };
                                            push_path(&mut out, r.output_path, saved);
                                        }
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::JpgSizeReducer => {
                                for f in &files {
                                    match optimize::reduce_jpg_to_kb(f, &out_dir, target_kb) {
                                        Ok(r) => {
                                            push_path(
                                                &mut out,
                                                r.output_path,
                                                format!(
                                                    "{} → {} · {}",
                                                    fmt_bytes(r.original_bytes),
                                                    fmt_bytes(r.output_bytes),
                                                    r.detail
                                                ),
                                            );
                                        }
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::GifCompress => {
                                let r = optimize::compress_gif(&files[0], &out_dir, gif_colors, gif_scale)?;
                                push_path(
                                    &mut out,
                                    r.output_path,
                                    format!("{} → {} · {}", fmt_bytes(r.original_bytes), fmt_bytes(r.output_bytes), r.detail),
                                );
                            }
                            ToolId::SvgCompress => {
                                for f in &files {
                                    match optimize::compress_svg(f, &out_dir) {
                                        Ok(r) => {
                                            let pct = r.saved_percent().max(0.0);
                                            let detail = format!(
                                                "{} → {} (-{:.0}%)",
                                                fmt_bytes(r.original_bytes),
                                                fmt_bytes(r.output_bytes),
                                                pct
                                            );
                                            push_path(&mut out, r.output_path, detail);
                                        }
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::ExifMetadata => {
                                for f in &files {
                                    match optimize::strip_exif_metadata(f, &out_dir) {
                                        Ok(p) => push_path(&mut out, p, "EXIF metadata stripped".into()),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::Resize => {
                                for f in &files {
                                    match geometry::resize_image(
                                        f,
                                        &out_dir,
                                        resize_w,
                                        resize_h,
                                        keep_aspect,
                                        resize_pct,
                                        Some(&opt_fmt),
                                    ) {
                                        Ok(p) => push_path(&mut out, p, "Resized".into()),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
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
                                push_path(&mut out, p, if crop_circle { "Circle crop PNG".into() } else { "Cropped".into() });
                            }
                            ToolId::RotateFlip => {
                                for f in &files {
                                    match geometry::rotate_flip_image(
                                        f,
                                        &out_dir,
                                        rotate_deg,
                                        flip_h,
                                        flip_v,
                                        Some(&opt_fmt),
                                    ) {
                                        Ok(p) => push_path(&mut out, p, "Rotated / Flipped".into()),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::Straighten => {
                                let p = geometry::straighten_image(&files[0], &out_dir, straighten_angle, straighten_crop, &single_ext)?;
                                push_path(&mut out, p, format!("Straightened {:.1}°", straighten_angle));
                            }
                            ToolId::SplitGrid => {
                                let p = geometry::split_image_grid(&files[0], &out_dir, split_rows, split_cols, &single_ext)?;
                                push_path(&mut out, p, format!("{}×{} tiles ZIP", split_rows, split_cols));
                            }
                            ToolId::Combine => {
                                let p = geometry::combine_images(&files, &out_dir, combine_layout, combine_spacing, [255, 255, 255, 0], &single_ext)?;
                                push_path(&mut out, p, format!("Combined {} images", files.len()));
                            }
                            ToolId::Watermark => {
                                let mode = if wm_kind == "Logo" {
                                    if let Some(arc_im) = wm_logo_img {
                                        WatermarkMode::LogoImage(arc_im)
                                    } else {
                                        let lp = wm_logo
                                            .ok_or_else(|| "Choose a logo image first".to_string())?;
                                        // Decode once before the batch loop.
                                        let loaded = image_tools::load_image_oriented(&lp)?;
                                        WatermarkMode::LogoImage(Arc::new(loaded))
                                    }
                                } else {
                                    if wm_text.trim().is_empty() {
                                        return Err("Enter watermark text first".into());
                                    }
                                    WatermarkMode::Text(wm_text)
                                };
                                for f in &files {
                                    match edit::watermark_image(
                                        f,
                                        &out_dir,
                                        &mode,
                                        wm_opacity,
                                        wm_scale,
                                        wm_pos,
                                        wm_color,
                                        &single_ext,
                                    ) {
                                        Ok(p) => push_path(&mut out, p, "Watermarked".into()),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                            ToolId::AddText => {
                                if add_text_val.trim().is_empty() {
                                    return Err("Enter caption text first".into());
                                }
                                let p = edit::add_text_to_image(&files[0], &out_dir, &add_text_val, add_text_size, wm_color, add_text_x, add_text_y, add_text_backdrop, &single_ext)?;
                                push_path(&mut out, p, "Text added".into());
                            }
                            ToolId::DateStamp => {
                                let custom = (!date_custom.trim().is_empty()).then_some(date_custom.as_str());
                                for f in &files {
                                    match edit::add_date_stamp(f, &out_dir, custom, date_style, wm_pos, &single_ext) {
                                        Ok(p) => push_path(&mut out, p, "Date stamped".into()),
                                        Err(e) => record_err(&mut errs, f, e),
                                    }
                                }
                            }
                        ToolId::ContrastDuotone => {
                            let p = edit::adjust_contrast_duotone(&files[0], &out_dir, tone_b, tone_c, tone_s, tone_duo, &single_ext)?;
                            push_path(&mut out, p, "Adjusted color/tone".into());
                        }
                        ToolId::BlurRedact => {
                            if redact_boxes.is_empty() {
                                return Err("Drag on the image to draw at least one region first".into());
                            }
                            let p = edit::apply_redactions(&files[0], &out_dir, &redact_boxes, &single_ext)?;
                            push_path(&mut out, p, format!("{} region(s) redacted", redact_boxes.len()));
                        }
                        ToolId::ScreenshotBeautifier => {
                            let p = edit::beautify_screenshot(&files[0], &out_dir, beautify_pad, beautify_rad, beautify_shadow, beautify_dots, beautify_bg, &single_ext)?;
                            push_path(&mut out, p, "Framed screenshot".into());
                        }
                        ToolId::PixelArt => {
                            let p = edit::image_to_pixel_art(&files[0], &out_dir, pixel_block, pixel_colors, pixel_svg)?;
                            push_path(&mut out, p, if pixel_svg { "Pixel art SVG".into() } else { "Pixel art PNG".into() });
                        }
                        ToolId::ImagesToPdf => {
                            let p = pdf_gif::images_to_pdf(&files, &out_dir, pdf_mode, pdf_margin)?;
                            push_path(&mut out, p, format!("{} page(s) PDF", files.len()));
                        }
                        ToolId::PdfToImages => {
                            let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                            let paths = pdf_gif::pdf_to_images(&files[0], &out_dir, &pdf_spec, pdf_dpi, ext, pdf_zip)?;
                            for p in paths {
                                push_path(&mut out, p, format!("Rendered at {} DPI", pdf_dpi));
                            }
                        }
                        ToolId::ExtractPdfImages => {
                            let p = pdf_gif::extract_images_from_pdf(&files[0], &out_dir)?;
                            push_path(&mut out, p, "Extracted embedded images ZIP".into());
                        }
                        ToolId::GifMaker => {
                            let p = pdf_gif::make_gif(&files, &out_dir, gif_fps, gif_max_w)?;
                            push_path(&mut out, p, format!("Animated GIF · {} fps", gif_fps));
                        }
                        ToolId::GifFrameExtractor => {
                            let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                            let p = pdf_gif::extract_gif_frames(&files[0], &out_dir, ext)?;
                            push_path(&mut out, p, "Extracted GIF frames ZIP".into());
                        }
                        ToolId::QrCode => {
                            let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                            let (p, _bmp) = utilities::generate_qr_code(&qr_text, &out_dir, &qr_fg, &qr_bg, qr_size, ext)?;
                            push_path(&mut out, p, format!("QR code {}", ext.to_uppercase()));
                        }
                        ToolId::Base64 => {
                            let p = utilities::decode_base64_to_image(&b64_input, &out_dir)?;
                            push_path(&mut out, p, "Decoded image from Base64".into());
                        }
                        ToolId::Favicon => {
                            let p = utilities::generate_favicon_ico(&files[0], &out_dir, favicon_pack)?;
                            push_path(&mut out, p, if favicon_pack { "Web icon pack ZIP".into() } else { "Multi-size ICO (16..256)".into() });
                        }
                        ToolId::ImageToSvg => {
                            let p = utilities::raster_to_svg(&files[0], &out_dir, svg_color_mode, svg_detail)?;
                            push_path(&mut out, p, "Vector SVG traced".into());
                        }
                        ToolId::UrlToImage => {
                            let ext = if opt_fmt == "original" { "png" } else { &opt_fmt };
                            let p = utilities::capture_url_to_image(&url_input, &out_dir, url_w, url_h, url_full, ext)?;
                            push_path(&mut out, p, format!("Web capture {}", ext.to_uppercase()));
                        }
                        ToolId::RemoveBg => {
                            let bg = rembg_solid.then(|| image_tools::parse_hex_color(&rembg_hex, [255, 255, 255]));
                            let p = ai_ocr::remove_background_ai(&data_dir, &files[0], &out_dir, bg, &single_ext)?;
                            push_path(&mut out, p, "Background removed".into());
                        }
                        ToolId::Upscale => {
                            let in_dims = image::ImageReader::open(&files[0])
                                .ok()
                                .and_then(|r| r.with_guessed_format().ok())
                                .and_then(|r| r.into_decoder().ok())
                                .map(|mut d| {
                                    use image::ImageDecoder;
                                    let (w, h) = d.dimensions();
                                    let o = d.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
                                    match o {
                                        image::metadata::Orientation::Rotate90
                                        | image::metadata::Orientation::Rotate270
                                        | image::metadata::Orientation::Rotate90FlipH
                                        | image::metadata::Orientation::Rotate270FlipH => (h, w),
                                        _ => (w, h),
                                    }
                                });
                            let p = ai_ocr::upscale_image_ai(&data_dir, &files[0], &out_dir, upscale_scale, upscale_anime, &single_ext)?;
                            let detail = match (in_dims, image::image_dimensions(&p).ok()) {
                                (Some((iw, ih)), Some((ow, oh))) => {
                                    format!("Upscaled {}x · {}×{} → {}×{}", upscale_scale, iw, ih, ow, oh)
                                }
                                _ => format!("Upscaled {}x", upscale_scale),
                            };
                            push_path(&mut out, p, detail);
                        }
                        ToolId::ColorPicker | ToolId::Compare | ToolId::Ocr => {}
                    }
                    Ok((out, errs))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (session, res)
            },
            |(session, res)| ImageMessage::TaskDone { session, res },
        )
    }

    pub fn view(&self, p: theme::Palette, dark: bool, content_width: f32) -> Element<'_, ImageMessage> {
        match self.active_tool {
            None => self.view_hub(p, content_width),
            Some(id) => self.view_tool(id, p, dark),
        }
    }

    fn view_hub(&self, p: theme::Palette, content_width: f32) -> Element<'_, ImageMessage> {
        let search_bar = container(
            row![
                icons::search(14.0, p.muted),
                text_input("Search image tools...", &self.search)
                    .on_input(ImageMessage::SearchChanged)
                    .padding(Padding::from([8, 6]))
                    .size(13.0)
                    .width(Length::Fill)
                    .style(theme::input_style(p)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill);

        let mut pills = row![].spacing(6).align_y(Alignment::Center);
        for &cat in ToolCategory::ALL {
            pills = pills.push(
                button(text(cat.label()).size(11.5))
                    .on_press(ImageMessage::CategorySelected(cat))
                    .padding(Padding::from([5, 11]))
                    .style(theme::filter_btn_style(p, self.category == cat)),
            );
        }

        let needle = self.search.trim().to_ascii_lowercase();
        let filtered: Vec<_> = all_tools()
            .iter()
            .filter(|m| {
                (self.category == ToolCategory::All || m.category == self.category)
                    && (needle.is_empty()
                        || m.title.to_ascii_lowercase().contains(&needle)
                        || m.subtitle.to_ascii_lowercase().contains(&needle))
            })
            .copied()
            .collect();

        let gap = 12.0_f32;
        let tile_side = ((content_width - 4.0 * gap) / 5.0).floor().max(84.0);
        let icon_box_sz = (tile_side * 0.36).round().clamp(36.0, 68.0);
        let icon_sz = (icon_box_sz * 0.48).round().clamp(18.0, 32.0);
        let label_sz = if tile_side < 105.0 { 11.0 } else { 12.5 };

        let mut grid = Column::new().spacing(gap).width(Length::Fill);
        if filtered.is_empty() {
            grid = grid.push(
                container(text("No matching tools.").size(13.0).color(p.muted))
                    .padding(32)
                    .width(Length::Fill)
                    .center_x(Length::Fill),
            );
        } else {
            for chunk in filtered.chunks(5) {
                let mut r = row![].spacing(gap).width(Length::Fill);
                for meta in chunk {
                    let tile_label = short_tile_title(meta.id);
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
                        text(meta.subtitle).size(11.5).color(p.text),
                        tooltip::Position::Bottom,
                    )
                    .gap(6.0)
                    .padding(6.0)
                    .delay(Duration::from_millis(350))
                    .style(theme::card_style(p));
                    r = r.push(container(tile_wrapped).width(Length::FillPortion(1)));
                }
                for _ in chunk.len()..5 {
                    r = r.push(space::horizontal().width(Length::FillPortion(1)));
                }
                grid = grid.push(r);
            }
        }

        column![
            search_bar,
            pills.wrap().vertical_spacing(6),
            scrollable(grid)
                .height(Length::Fill)
                .direction(theme::hidden_scroll_dir())
                .style(theme::scroll_style(p)),
        ]
        .spacing(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_tool(&self, id: ToolId, p: theme::Palette, dark: bool) -> Element<'_, ImageMessage> {
        let meta = tool_meta(id);
        let back_btn = button(
            row![icons::arrow_left(13.0, p.text), text("Image").size(12.0)]
                .spacing(5)
                .align_y(Alignment::Center),
        )
        .on_press(ImageMessage::BackToHub)
        .padding(Padding::from([6, 10]))
        .style(theme::secondary_btn_style(p));

        let mut top = row![
            back_btn,
            column![
                text(meta.title).size(14.5).color(p.text),
                text(meta.subtitle).size(11.0).color(p.muted),
            ]
            .spacing(1)
            .width(Length::Fill),
        ]
        .spacing(12)
        .align_y(Alignment::Center);

        if !matches!(id, ToolId::QrCode | ToolId::UrlToImage)
            && !(id == ToolId::Base64 && self.b64_mode == "Decode")
        {
            if !self.files.is_empty() {
                top = top.push(
                    button(text("Clear").size(11.5))
                        .on_press(ImageMessage::ClearFiles)
                        .padding(Padding::from([6, 10]))
                        .style(theme::ghost_btn_style(p)),
                );
            }
            top = top.push(
                button(
                    text(if Self::tool_accepts_multiple(id) {
                        "Add Files"
                    } else {
                        "Choose File"
                    })
                    .size(12.0),
                )
                .on_press(ImageMessage::PickFiles)
                .padding(Padding::from([6, 12]))
                .style(theme::secondary_btn_style(p)),
            );
        }

        let mut body = Column::new().spacing(12).width(Length::Fill).height(Length::Fill);
        body = body.push(top);

        if let Some(err) = &self.error {
            body = body.push(
                container(
                    row![
                        icons::alert(14.0, p.error_fg),
                        text(err.as_str()).size(11.5).color(p.error_fg).width(Length::Fill),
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

        // AI model installer gate if not yet installed.
        if (id == ToolId::RemoveBg && !self.rembg_ready)
            || (id == ToolId::Upscale && !self.upscale_ready)
        {
            let which = if id == ToolId::RemoveBg {
                "Remove Background"
            } else {
                "Upscale AI"
            };
            let desc = if id == ToolId::RemoveBg {
                "Downloads ONNX Runtime + Silueta model (~105 MB) into Hustfy\\tools\\ai\\ once. Removed cleanly on uninstall."
            } else {
                "Downloads Real-ESRGAN Vulkan binary + models (~45 MB) into Hustfy\\tools\\ai\\ once. Removed cleanly on uninstall."
            };
            let install_card: Element<'_, ImageMessage> = if self.ai_installing.as_deref() == Some(which) {
                container(
                    column![
                        text(format!(
                            "{} {:.0}%",
                            self.ai_install_stage,
                            self.ai_install_progress.clamp(0.0, 100.0)
                        ))
                        .size(12.5)
                        .color(p.text),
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
                        text(format!("{} offline model required", which)).size(13.5).color(p.text),
                        text(desc).size(11.5).color(p.muted),
                        button(text("Install in tools\\ai").size(12.5))
                            .on_press_maybe(self.ai_installing.is_none().then(|| ImageMessage::InstallAiModel(which.into())))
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

        let left_area = self.view_preview_or_files(id, p, dark);
        let right_controls = self.view_controls(id, p);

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
            .height(Length::Fill)
            .padding(Padding::from([0, 0])),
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
                .spacing(8)
                .align_y(Alignment::Center);
                if is_deleted {
                    item_row = item_row.push(text("Deleted").size(11.5).color(p.error_fg));
                } else {
                    item_row = item_row
                        .push(text("Done").size(11.5).color(p.success))
                        .push(tip(
                            button(icons::folder(14.0, p.text))
                                .on_press(ImageMessage::OpenPath(r.path.clone()))
                                .padding(Padding::from([5, 8]))
                                .style(theme::secondary_btn_style(p)),
                            "Open file location",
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

    fn view_preview_or_files(&self, id: ToolId, p: theme::Palette, dark: bool) -> Element<'_, ImageMessage> {
        if id == ToolId::ExifMetadata && !self.exif_rows.is_empty() {
            let mut list = Column::new().spacing(4).width(Length::Fill);
            if self.files.len() > 1 {
                let first_name = self
                    .files
                    .first()
                    .and_then(|f| f.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                list = list.push(
                    text(format!(
                        "{} files queued — showing tags for {}",
                        self.files.len(),
                        first_name
                    ))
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

        if matches!(id, ToolId::Ocr | ToolId::Base64) && !self.text_output.is_empty() {
            let display_str = if id == ToolId::Base64 && self.text_output.len() > 2_048 {
                let total_chars = self.text_output.chars().count();
                let preview: String = self.text_output.chars().take(2_048).collect();
                format!(
                    "{}…\n\n[Showing first 2,048 of {} characters — click Copy Output for full text]",
                    preview, total_chars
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

        if matches!(id, ToolId::Combine | ToolId::ImagesToPdf | ToolId::GifMaker)
            && !self.files.is_empty()
            && !(id == ToolId::Combine && self.combine_show_preview && self.preview_handle.is_some())
        {
            let mut list = Column::new().spacing(6).width(Length::Fill);
            for (idx, f) in self.files.iter().enumerate() {
                let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                list = list.push(
                    container(
                        row![
                            text(format!("{}. {}", idx + 1, name)).size(12.0).color(p.text).width(Length::Fill),
                            button(text("↑").size(11.0))
                                .on_press(ImageMessage::MoveFileUp(idx))
                                .padding(Padding::from([3, 7]))
                                .style(theme::ghost_btn_style(p)),
                            button(text("↓").size(11.0))
                                .on_press(ImageMessage::MoveFileDown(idx))
                                .padding(Padding::from([3, 7]))
                                .style(theme::ghost_btn_style(p)),
                            button(icons::close(11.0, p.muted))
                                .on_press(ImageMessage::RemoveFile(idx))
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

        if let Some(handle) = &self.preview_handle {
            let (pw, ph) = self.preview_size;
            let (canvas_handle, cw, ch, mode) = match id {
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
                ToolId::BlurRedact => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::Redact {
                        boxes: self.redact_boxes.iter().map(|b| [b.x, b.y, b.w, b.h]).collect(),
                    },
                ),
                ToolId::SplitGrid => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::SplitGrid {
                        rows: self.split_rows,
                        cols: self.split_cols,
                    },
                ),
                ToolId::ColorPicker => (
                    handle.clone(),
                    pw,
                    ph,
                    CanvasMode::ColorPick {
                        point: self.picked_point,
                    },
                ),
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
                ToolId::Compare => {
                    if let Some(sh) = &self.compare_split_handle {
                        (
                            sh.clone(),
                            pw,
                            ph,
                            CanvasMode::Compare {
                                other: None,
                                split: self.compare_split,
                                split_active: true,
                                overlay_opacity: None,
                            },
                        )
                    } else {
                        (
                            handle.clone(),
                            pw,
                            ph,
                            CanvasMode::Compare {
                                other: None,
                                split: self.compare_split,
                                split_active: false,
                                overlay_opacity: None,
                            },
                        )
                    }
                }
                _ => (handle.clone(), pw, ph, CanvasMode::Preview),
            };
            return container(
                column![
                    image_canvas::interactive_canvas(canvas_handle, cw, ch, mode, dark)
                        .map(ImageMessage::Canvas),
                    row![
                        text(if let Some(pages) = self.pdf_page_count {
                            format!(
                                "{} · {} page{}",
                                self.files
                                    .first()
                                    .and_then(|p| p.file_name())
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("PDF"),
                                pages,
                                if pages == 1 { "" } else { "s" }
                            )
                        } else if id == ToolId::QrCode {
                            "Live QR preview".into()
                        } else if self.files.is_empty()
                            || id == ToolId::UrlToImage
                            || (id == ToolId::Base64 && self.b64_mode == "Decode")
                        {
                            format!("{}×{} px", self.orig_size.0, self.orig_size.1)
                        } else {
                            format!(
                                "{}×{} px · {} file{}",
                                self.orig_size.0,
                                self.orig_size.1,
                                self.files.len(),
                                if self.files.len() == 1 { "" } else { "s" }
                            )
                        })
                        .size(11.0)
                        .color(p.muted),
                    ]
                    .padding(Padding::from([4, 6])),
                ]
                .spacing(4)
                .height(Length::Fill),
            )
            .padding(8)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card_style(p))
            .into();
        }

        let prompt = match id {
            ToolId::QrCode => "Enter text or URL on the right, then click Generate QR.",
            ToolId::UrlToImage => "Enter a public website URL on the right to capture.",
            ToolId::Base64 if self.b64_mode == "Decode" => "Paste Base64 or Data URL on the right.",
            _ if !self.files.is_empty() => "File loaded. Adjust settings on the right and click Run.",
            _ => "Drop files here or click Choose File.",
        };
        container(
            column![
                icons::upload(18.0, p.muted),
                text(prompt).size(12.5).color(p.muted),
                if !matches!(id, ToolId::QrCode | ToolId::UrlToImage)
                    && !(id == ToolId::Base64 && self.b64_mode == "Decode")
                    && self.files.is_empty()
                {
                    Element::from(
                        button(text("Choose File").size(12.0))
                            .on_press(ImageMessage::PickFiles)
                            .padding(Padding::from([7, 14]))
                            .style(theme::primary_btn_style(p)),
                    )
                } else {
                    space::vertical().height(0).into()
                },
            ]
            .spacing(10)
            .align_x(Alignment::Center),
        )
        .padding(24)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(theme::dropzone_style(p, false))
        .into()
    }

    fn view_controls(&self, id: ToolId, p: theme::Palette) -> Element<'_, ImageMessage> {
        let mut c = Column::new().spacing(10).width(Length::Fill);

        let fmt_picker = |opts: Vec<&'static str>, current: &str| {
            let list: Vec<String> = opts.into_iter().map(|s| s.to_string()).collect();
            pick_list(list, Some(current.to_string()), ImageMessage::FormatChanged)
                .text_size(12.0)
                .padding(Padding::from([6, 10]))
                .width(Length::Fill)
                .style(theme::pick_style(p))
                .menu_style(theme::menu_style(p))
        };

        let run_label = match id {
            ToolId::QrCode => "Generate QR",
            ToolId::UrlToImage => "Capture URL",
            ToolId::Ocr => "Extract Text",
            ToolId::RemoveBg => "Remove Background",
            ToolId::Upscale => "Upscale Image",
            ToolId::ExifMetadata => "Strip EXIF & Save Copy",
            ToolId::Base64 if self.b64_mode == "Decode" => "Decode to Image",
            ToolId::Base64 => "Encode Base64",
            _ => "Process & Save",
        };

        match id {
            ToolId::Compress => {
                c = c
                    .push(text(format!("Quality: {}%", self.opt_quality)).size(12.0).color(p.text))
                    .push(slider(10..=100, self.opt_quality, ImageMessage::QualityChanged).style(theme::slider_style(p)))
                    .push(text("Output format").size(11.5).color(p.muted))
                    .push(fmt_picker(vec!["original", "jpg", "png", "webp"], &self.opt_format));
            }
            ToolId::JpgSizeReducer => {
                c = c
                    .push(text("Target max size (KB)").size(11.5).color(p.muted))
                    .push(text_input("200", &self.opt_target_kb).on_input(ImageMessage::TargetKbChanged).on_submit(ImageMessage::Run).size(12.5).padding(Padding::from([7, 10])).style(theme::input_style(p)));
            }
            ToolId::GifCompress => {
                let colors: Vec<String> = ["32", "64", "128", "256"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(text("Max colors").size(11.5).color(p.muted))
                    .push(pick_list(colors, Some(self.gif_colors.clone()), ImageMessage::GifColorsChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text(format!("Scale: {}%", self.gif_scale)).size(12.0).color(p.text))
                    .push(slider(25..=100, self.gif_scale, ImageMessage::GifScaleChanged).style(theme::slider_style(p)));
            }
            ToolId::SvgCompress => {
                c = c.push(text("Removes XML comments, metadata, editor attributes & whitespace.").size(11.5).color(p.muted));
            }
            ToolId::ExifMetadata => {
                c = c.push(text("Left panel displays all EXIF/camera tags. Click below to save a clean copy without GPS/metadata.").size(11.5).color(p.muted));
                if !self.exif_rows.is_empty() {
                    let report = self.exif_rows.iter().map(|(k, v)| format!("{}: {}", k, v)).collect::<Vec<_>>().join("\n");
                    c = c.push(button(text(if self.copied_flash { "Copied!" } else { "Copy Report" }).size(12.0)).on_press(ImageMessage::CopyText(report)).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)));
                }
            }
            ToolId::Resize => {
                let live_dims = (self.orig_size.0 > 0 && self.orig_size.1 > 0).then(|| {
                    geometry::compute_resized_dims(
                        self.orig_size.0,
                        self.orig_size.1,
                        parse_u32(&self.resize_w),
                        parse_u32(&self.resize_h),
                        self.resize_keep_aspect,
                        self.resize_pct.trim().parse::<f32>().ok().filter(|v| *v > 0.0),
                    )
                });
                c = c
                    .push(row![
                        column![text("Width (px)").size(11.0).color(p.muted), text_input("auto", &self.resize_w).on_input(ImageMessage::ResizeWChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                        column![text("Height (px)").size(11.0).color(p.muted), text_input("auto", &self.resize_h).on_input(ImageMessage::ResizeHChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                    ].spacing(8));
                if let Some((lw, lh)) = live_dims {
                    c = c.push(text(format!("Output: {} × {} px", lw, lh)).size(11.5).color(p.muted));
                }
                c = c
                    .push(checkbox(self.resize_keep_aspect).label("Keep aspect ratio").on_toggle(ImageMessage::KeepAspectToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text("Or scale by % (overrides W/H)").size(11.0).color(p.muted))
                    .push(text_input("e.g. 50", &self.resize_pct).on_input(ImageMessage::ResizePctChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(text("Quick presets").size(11.0).color(p.muted))
                    .push(row![
                        button(text("50%").size(10.5)).on_press(ImageMessage::ResizePreset("50%")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1920×1080").size(10.5)).on_press(ImageMessage::ResizePreset("1920x1080")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1280×720").size(10.5)).on_press(ImageMessage::ResizePreset("1280x720")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                    ].spacing(5))
                    .push(row![
                        button(text("1080×1080").size(10.5)).on_press(ImageMessage::ResizePreset("1080x1080")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                        button(text("1080×1920").size(10.5)).on_press(ImageMessage::ResizePreset("1080x1920")).padding(Padding::from([4, 7])).style(theme::secondary_btn_style(p)),
                    ].spacing(5))
                    .push(text("Output format").size(11.5).color(p.muted))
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
                    .push(text("Drag corners/edges to resize, inside to move, outside to redraw, or enter exact pixels below.").size(11.5).color(p.muted))
                    .push(text(format!("Selection: {} × {} px ({}, {})", cw_px, ch_px, cx_px, cy_px)).size(12.0).color(p.text))
                    .push(row![
                        column![text("X (px)").size(10.5).color(p.muted), text_input("0", &self.crop_x_str).on_input(|v| ImageMessage::CropInputChanged { field: 'x', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                        column![text("Y (px)").size(10.5).color(p.muted), text_input("0", &self.crop_y_str).on_input(|v| ImageMessage::CropInputChanged { field: 'y', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                    ].spacing(8))
                    .push(row![
                        column![text("W (px)").size(10.5).color(p.muted), text_input("1", &self.crop_w_str).on_input(|v| ImageMessage::CropInputChanged { field: 'w', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                        column![text("H (px)").size(10.5).color(p.muted), text_input("1", &self.crop_h_str).on_input(|v| ImageMessage::CropInputChanged { field: 'h', value: v }).size(12.0).padding(Padding::from([5, 8])).style(theme::input_style(p))].spacing(3).width(Length::Fill),
                    ].spacing(8));
                if self.crop_circle {
                    c = c.push(text("Aspect ratio: 1:1 (locked by circle crop)").size(11.5).color(p.muted));
                } else {
                    c = c.push(pick_list(aspects, Some(self.crop_aspect.clone()), ImageMessage::CropAspectChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                }
                c = c.push(checkbox(self.crop_circle).label("Circle crop (transparent PNG)").on_toggle(ImageMessage::CropCircleToggled).style(theme::checkbox_style(p)).text_size(12.0));
                if !self.crop_circle {
                    c = c
                        .push(text("Output format").size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                }
                c = c.push(button(text("Reset box").size(11.5)).on_press(ImageMessage::ResetCrop).padding(Padding::from([6, 10])).style(theme::secondary_btn_style(p)));
            }
            ToolId::RotateFlip => {
                c = c
                    .push(text(format!("Rotation: {}°", self.rotate_deg)).size(12.0).color(p.text))
                    .push(row![
                        button(text("0°").size(11.5)).on_press(ImageMessage::RotateDegSet(0)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 0)),
                        button(text("90°").size(11.5)).on_press(ImageMessage::RotateDegSet(90)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 90)),
                        button(text("180°").size(11.5)).on_press(ImageMessage::RotateDegSet(180)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 180)),
                        button(text("270°").size(11.5)).on_press(ImageMessage::RotateDegSet(270)).padding(Padding::from([5, 10])).style(theme::filter_btn_style(p, self.rotate_deg == 270)),
                    ].spacing(6))
                    .push(checkbox(self.flip_h).label("Flip horizontal").on_toggle(ImageMessage::FlipHToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(checkbox(self.flip_v).label("Flip vertical").on_toggle(ImageMessage::FlipVToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(fmt_picker(vec!["original", "png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::Straighten => {
                c = c
                    .push(text(format!("Angle: {:.1}°", self.straighten_angle)).size(12.0).color(p.text))
                    .push(slider(-45.0..=45.0, self.straighten_angle, ImageMessage::StraightenAngleChanged).step(0.5_f32).style(theme::slider_style(p)))
                    .push(checkbox(self.straighten_auto_crop).label("Auto-crop empty corners").on_toggle(ImageMessage::StraightenAutoCropToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::SplitGrid => {
                c = c
                    .push(text(format!("Rows: {}", self.split_rows)).size(12.0).color(p.text))
                    .push(slider(1..=6, self.split_rows, ImageMessage::SplitRowsChanged).style(theme::slider_style(p)))
                    .push(text(format!("Columns: {}", self.split_cols)).size(12.0).color(p.text))
                    .push(slider(1..=6, self.split_cols, ImageMessage::SplitColsChanged).style(theme::slider_style(p)))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::Combine => {
                let modes: Vec<String> = ["Horizontal", "Vertical", "Grid"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(pick_list(modes, Some(self.combine_mode.clone()), ImageMessage::CombineModeChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.combine_mode == "Grid" {
                    c = c.push(text("Grid columns").size(11.5).color(p.muted)).push(text_input("2", &self.combine_cols).on_input(ImageMessage::CombineColsChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
                }
                c = c
                    .push(text("Spacing (px)").size(11.5).color(p.muted))
                    .push(text_input("12", &self.combine_spacing).on_input(ImageMessage::CombineSpacingChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                if !self.results.is_empty() {
                    c = c.push(
                        button(
                            text(if self.combine_show_preview {
                                "Edit file order"
                            } else {
                                "Show result"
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
            ToolId::Watermark => {
                let kinds: Vec<String> = ["Text", "Logo"].iter().map(|s| s.to_string()).collect();
                let positions: Vec<String> = WatermarkPos::ALL.iter().map(|p| p.label().to_string()).collect();
                c = c.push(pick_list(kinds, Some(self.wm_kind.clone()), ImageMessage::WatermarkKindChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.wm_kind == "Text" {
                    c = c
                        .push(text_input("Watermark text", &self.wm_text).on_input(ImageMessage::WatermarkTextChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                        .push(text("Text color (hex)").size(11.0).color(p.muted))
                        .push(text_input("#FFFFFF", &self.wm_color).on_input(ImageMessage::WatermarkColorChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
                } else {
                    c = c.push(button(text(self.logo_file.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("Choose Logo")).size(12.0)).on_press(ImageMessage::PickLogoFile).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)));
                }
                c = c
                    .push(text(format!("Opacity: {:.0}%", self.wm_opacity * 100.0)).size(11.5).color(p.text))
                    .push(slider(0.1..=1.0, self.wm_opacity, ImageMessage::WatermarkOpacityChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("Scale: {:.0}%", self.wm_scale)).size(11.5).color(p.text))
                    .push(if self.wm_kind == "Logo" {
                        slider(5.0..=60.0, self.wm_scale.clamp(5.0, 60.0), ImageMessage::WatermarkScaleChanged).step(1.0_f32).style(theme::slider_style(p))
                    } else {
                        slider(2.0..=30.0, self.wm_scale.clamp(2.0, 30.0), ImageMessage::WatermarkScaleChanged).step(1.0_f32).style(theme::slider_style(p))
                    })
                    .push(pick_list(positions, Some(self.wm_pos.clone()), ImageMessage::WatermarkPosChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::AddText => {
                c = c
                    .push(text_input("Caption text...", &self.add_text_val).on_input(ImageMessage::AddTextValueChanged).size(12.5).padding(Padding::from([7, 10])).style(theme::input_style(p)))
                    .push(text(format!("Font size: {:.0}px", self.add_text_size)).size(11.5).color(p.text))
                    .push(slider(16.0..=160.0, self.add_text_size, ImageMessage::AddTextSizeChanged).step(2.0_f32).style(theme::slider_style(p)))
                    .push(text(format!("X position: {:.0}%", self.add_text_x * 100.0)).size(11.5).color(p.text))
                    .push(slider(0.0..=1.0, self.add_text_x, ImageMessage::AddTextXChanged).step(0.02_f32).style(theme::slider_style(p)))
                    .push(text(format!("Y position: {:.0}%", self.add_text_y * 100.0)).size(11.5).color(p.text))
                    .push(slider(0.0..=1.0, self.add_text_y, ImageMessage::AddTextYChanged).step(0.02_f32).style(theme::slider_style(p)))
                    .push(text_input("#FFFFFF", &self.wm_color).on_input(ImageMessage::WatermarkColorChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(checkbox(self.add_text_backdrop).label("Dark pill backdrop").on_toggle(ImageMessage::AddTextBackdropToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::DateStamp => {
                let styles: Vec<String> = ["90s Film", "Clean Minimal"].iter().map(|s| s.to_string()).collect();
                let positions: Vec<String> = WatermarkPos::ALL
                    .iter()
                    .filter(|pos| **pos != WatermarkPos::Tiled)
                    .map(|p| p.label().to_string())
                    .collect();
                c = c
                    .push(text("Custom date (blank = EXIF / file date)").size(11.0).color(p.muted))
                    .push(text_input("e.g. '26 12 28", &self.date_custom).on_input(ImageMessage::DateCustomChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(pick_list(styles, Some(self.date_style.clone()), ImageMessage::DateStyleChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(pick_list(positions, Some(self.wm_pos.clone()), ImageMessage::WatermarkPosChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::ContrastDuotone => {
                let tones: Vec<String> = ["None", "Mono B&W", "Sepia", "Cyan / Navy", "Sunset", "Emerald"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(text(format!("Brightness: {:+.0}%", self.tone_brightness * 100.0)).size(11.5).color(p.text))
                    .push(slider(-0.8..=0.8, self.tone_brightness, ImageMessage::BrightnessChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("Contrast: {:+.0}%", self.tone_contrast * 100.0)).size(11.5).color(p.text))
                    .push(slider(-0.8..=1.0, self.tone_contrast, ImageMessage::ContrastChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text(format!("Saturation: {:+.0}%", self.tone_saturation * 100.0)).size(11.5).color(p.text))
                    .push(slider(-1.0..=1.0, self.tone_saturation, ImageMessage::SaturationChanged).step(0.05_f32).style(theme::slider_style(p)))
                    .push(text("Duotone preset").size(11.0).color(p.muted))
                    .push(pick_list(tones, Some(self.tone_duotone.clone()), ImageMessage::DuotoneChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format))
                    .push(button(text("Reset").size(11.5)).on_press(ImageMessage::ResetTone).padding(Padding::from([5, 10])).style(theme::secondary_btn_style(p)));
            }
            ToolId::BlurRedact => {
                let kinds: Vec<String> = ["Blur", "Pixelate", "Black Box"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(text("Drag rectangles over faces or sensitive text.").size(11.5).color(p.muted))
                    .push(pick_list(kinds, Some(self.redact_kind.clone()), ImageMessage::RedactKindChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text(format!("Strength: {}", self.redact_strength)).size(11.5).color(p.text))
                    .push(slider(4..=36, self.redact_strength, ImageMessage::RedactStrengthChanged).style(theme::slider_style(p)))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format))
                    .push(row![
                        button(text("Undo").size(11.5)).on_press_maybe((!self.redact_boxes.is_empty()).then_some(ImageMessage::UndoRedact)).padding(Padding::from([6, 10])).style(theme::secondary_btn_style(p)),
                        button(text("Clear boxes").size(11.5)).on_press_maybe((!self.redact_boxes.is_empty()).then_some(ImageMessage::ClearRedact)).padding(Padding::from([6, 10])).style(theme::ghost_btn_style(p)),
                    ].spacing(6));
            }
            ToolId::ScreenshotBeautifier => {
                let bgs: Vec<String> = BeautifyBg::ALL.iter().map(|b| b.label().to_string()).collect();
                c = c
                    .push(pick_list(bgs, Some(self.beautify_bg.clone()), ImageMessage::BeautifyBgChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text(format!("Padding: {}px", self.beautify_pad)).size(11.5).color(p.text))
                    .push(slider(16..=160, self.beautify_pad, ImageMessage::BeautifyPadChanged).style(theme::slider_style(p)))
                    .push(text(format!("Corner radius: {}px", self.beautify_radius)).size(11.5).color(p.text))
                    .push(slider(0..=40, self.beautify_radius, ImageMessage::BeautifyRadiusChanged).style(theme::slider_style(p)))
                    .push(checkbox(self.beautify_shadow).label("Drop shadow").on_toggle(ImageMessage::BeautifyShadowToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(checkbox(self.beautify_dots).label("Window header dots").on_toggle(ImageMessage::BeautifyDotsToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text("Output format").size(11.0).color(p.muted))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::PixelArt => {
                c = c
                    .push(text(format!("Block size: {}px", self.pixel_block)).size(11.5).color(p.text))
                    .push(slider(4..=32, self.pixel_block, ImageMessage::PixelBlockChanged).style(theme::slider_style(p)))
                    .push(text(format!("Palette colors: {}", self.pixel_colors)).size(11.5).color(p.text))
                    .push(slider(4..=48, self.pixel_colors, ImageMessage::PixelColorsChanged).style(theme::slider_style(p)))
                    .push(checkbox(self.pixel_svg).label("Export crisp SVG instead of PNG").on_toggle(ImageMessage::PixelSvgToggled).style(theme::checkbox_style(p)).text_size(12.0));
            }
            ToolId::ImagesToPdf => {
                let modes: Vec<String> = PdfPageMode::ALL.iter().map(|m| m.label().to_string()).collect();
                c = c
                    .push(pick_list(modes, Some(self.pdf_page_mode.clone()), ImageMessage::PdfPageModeChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(text("Margin (pt)").size(11.0).color(p.muted))
                    .push(text_input("24", &self.pdf_margin).on_input(ImageMessage::PdfMarginChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
            }
            ToolId::PdfToImages => {
                let dpis: Vec<String> = ["150", "200", "300"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(text("Pages (e.g. all or 1-3, 5)").size(11.0).color(p.muted))
                    .push(text_input("all", &self.pdf_pages_spec).on_input(ImageMessage::PdfPagesSpecChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(text("DPI").size(11.0).color(p.muted))
                    .push(pick_list(dpis, Some(self.pdf_dpi.clone()), ImageMessage::PdfDpiChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(fmt_picker(vec!["png", "jpg", "webp", "bmp", "tiff"], &self.opt_format))
                    .push(checkbox(self.pdf_zip).label("Bundle multiple pages into ZIP").on_toggle(ImageMessage::PdfZipToggled).style(theme::checkbox_style(p)).text_size(12.0));
            }
            ToolId::ExtractPdfImages => {
                c = c.push(text("Extracts raw embedded JPEG/PNG images at original quality into a ZIP.").size(11.5).color(p.muted));
            }
            ToolId::GifMaker => {
                c = c
                    .push(text(format!("FPS: {}", self.gif_fps)).size(11.5).color(p.text))
                    .push(slider(1..=24, self.gif_fps, ImageMessage::GifFpsChanged).style(theme::slider_style(p)))
                    .push(text("Max width (px)").size(11.0).color(p.muted))
                    .push(text_input("640", &self.gif_max_w).on_input(ImageMessage::GifMaxWidthChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)));
            }
            ToolId::GifFrameExtractor => {
                c = c.push(text("Frame format").size(11.0).color(p.muted)).push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
            ToolId::QrCode => {
                c = c
                    .push(text_input("https://...", &self.qr_text).on_input(ImageMessage::QrTextChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([7, 10])).style(theme::input_style(p)))
                    .push(row![
                        column![text("Foreground").size(11.0).color(p.muted), text_input("#111111", &self.qr_fg).on_input(ImageMessage::QrFgChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                        column![text("Background").size(11.0).color(p.muted), text_input("#FFFFFF", &self.qr_bg).on_input(ImageMessage::QrBgChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                    ].spacing(8))
                    .push(text("Size (px)").size(11.0).color(p.muted))
                    .push(text_input("512", &self.qr_size).on_input(ImageMessage::QrSizeChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                    .push(fmt_picker(vec!["png", "jpg", "svg", "pdf"], &self.opt_format));
            }
            ToolId::Base64 => {
                let modes: Vec<String> = ["Encode", "Decode"].iter().map(|s| s.to_string()).collect();
                c = c.push(pick_list(modes, Some(self.b64_mode.clone()), ImageMessage::Base64ModeChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.b64_mode == "Encode" {
                    let fmts: Vec<String> = Base64Format::ALL.iter().map(|f| f.label().to_string()).collect();
                    c = c.push(pick_list(fmts, Some(self.b64_fmt.clone()), ImageMessage::Base64FormatChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                    if !self.text_output.is_empty() {
                        c = c.push(button(text(if self.copied_flash { "Copied!" } else { "Copy Output" }).size(12.0)).on_press(ImageMessage::CopyText(self.text_output.clone())).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)));
                    }
                } else if self.b64_input.len() > 2_048 {
                    c = c.push(
                        container(
                            row![
                                text(format!("Pasted {} payload", fmt_bytes(self.b64_input.len() as u64))).size(11.5).color(p.text).width(Length::Fill),
                                button(text("Clear").size(11.0)).on_press(ImageMessage::Base64InputChanged(String::new())).padding(Padding::from([4, 8])).style(theme::ghost_btn_style(p)),
                                button(text("Paste").size(11.5)).on_press(ImageMessage::PasteBase64).padding(Padding::from([4, 8])).style(theme::secondary_btn_style(p)),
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
                        text_input("Paste Base64 or data:image/...", &self.b64_input).on_input(ImageMessage::Base64InputChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([7, 10])).width(Length::Fill).style(theme::input_style(p)),
                        button(text("Paste").size(11.5)).on_press(ImageMessage::PasteBase64).padding(Padding::from([7, 10])).style(theme::secondary_btn_style(p)),
                    ].spacing(6).align_y(Alignment::Center));
                }
            }
            ToolId::Favicon => {
                c = c.push(checkbox(self.favicon_pack).label("Include web icon pack ZIP (Apple/Android/manifest)").on_toggle(ImageMessage::FaviconPackToggled).style(theme::checkbox_style(p)).text_size(12.0));
            }
            ToolId::ColorPicker => {
                c = c.push(text("Click any pixel on the image to inspect its color.").size(11.5).color(p.muted));
                if let Some(sc) = &self.picked_color {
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
                                    button(text(if self.copied_flash { "Copied" } else { "Copy" }).size(11.0)).on_press(ImageMessage::CopyText(sc.hex.clone())).padding(Padding::from([4, 8])).style(theme::secondary_btn_style(p)),
                                ].spacing(8).align_y(Alignment::Center),
                                text(format!("RGB: ({}, {}, {})", sc.rgb[0], sc.rgb[1], sc.rgb[2])).size(11.5).color(p.muted),
                                text(format!("HSL: ({}°, {}%, {}%)", sc.hsl.0, sc.hsl.1, sc.hsl.2)).size(11.5).color(p.muted),
                                text(format!("WCAG vs White: {:.2}:1 · vs Black: {:.2}:1", sc.contrast_white, sc.contrast_black)).size(11.0).color(p.muted),
                            ].spacing(6),
                        )
                        .padding(10)
                        .style(theme::card_style(p)),
                    );
                }
                if !self.palette.is_empty() {
                    let mut pal_row = row![].spacing(6);
                    for rgb in &self.palette {
                        let hex = format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]);
                        let rgb_c = *rgb;
                        pal_row = pal_row.push(tip(
                            button(space::horizontal().width(22).height(22))
                                .on_press(ImageMessage::CopyText(hex.clone()))
                                .padding(0)
                                .style(move |_, _| button::Style {
                                    background: Some(iced::Background::Color(iced::Color::from_rgb8(rgb_c[0], rgb_c[1], rgb_c[2]))),
                                    border: iced::Border { color: p.border_strong, width: 1.0, radius: 4.0.into() },
                                    ..Default::default()
                                }),
                            hex,
                            p,
                        ));
                    }
                    c = c.push(text("Dominant palette (click to copy)").size(11.0).color(p.muted)).push(pal_row);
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
                    .unwrap_or("Choose Image A");
                let name_b = self
                    .second_file
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("Choose Image B");
                c = c
                    .push(text("Image A (left)").size(11.0).color(p.muted))
                    .push(button(text(name_a).size(12.0)).on_press(ImageMessage::PickFirstCompareFile).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)))
                    .push(text("Image B (right)").size(11.0).color(p.muted))
                    .push(button(text(name_b).size(12.0)).on_press(ImageMessage::PickSecondFile).padding(Padding::from([7, 12])).width(Length::Fill).style(theme::secondary_btn_style(p)))
                    .push(pick_list(views, Some(self.compare_view.clone()), ImageMessage::CompareViewChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if self.compare_view == "Overlay" {
                    c = c
                        .push(text(format!("Overlay opacity: {:.0}%", self.compare_opacity * 100.0)).size(11.5).color(p.text))
                        .push(slider(0.0..=1.0, self.compare_opacity, ImageMessage::CompareOpacityChanged).step(0.05_f32).style(theme::slider_style(p)));
                }
                if self.orig_size.0 > 0 && self.second_orig_size.0 > 0 && self.orig_size != self.second_orig_size {
                    c = c.push(text(format!(
                        "Size mismatch: A is {}×{}, B is {}×{}.",
                        self.orig_size.0, self.orig_size.1, self.second_orig_size.0, self.second_orig_size.1
                    )).size(11.0).color(p.muted));
                }
                if let Some(sim) = self.compare_similarity {
                    c = c.push(text(format!("Similarity: {:.2}%", sim)).size(13.0).color(p.text));
                }
                c = c.push(text("Drag the vertical line on Split, blend with Overlay, or inspect pixel differences in Heatmap.").size(11.0).color(p.muted));
                return container(c).padding(12).style(theme::card_style(p)).into();
            }
            ToolId::ImageToSvg => {
                c = c
                    .push(checkbox(self.svg_color_mode).label("Full color trace (unchecked = B&W)").on_toggle(ImageMessage::SvgColorModeToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(text(format!("Detail level: {}", self.svg_detail)).size(11.5).color(p.text))
                    .push(slider(1..=10, self.svg_detail, ImageMessage::SvgDetailChanged).style(theme::slider_style(p)));
            }
            ToolId::UrlToImage => {
                c = c
                    .push(row![
                        text_input("https://example.com", &self.url_input).on_input(ImageMessage::UrlInputChanged).on_submit(ImageMessage::Run).size(12.0).padding(Padding::from([7, 10])).width(Length::Fill).style(theme::input_style(p)),
                        button(text("Paste").size(11.5)).on_press(ImageMessage::PasteUrl).padding(Padding::from([7, 10])).style(theme::secondary_btn_style(p)),
                    ].spacing(6).align_y(Alignment::Center))
                    .push(row![
                        column![text("Width").size(11.0).color(p.muted), text_input("1280", &self.url_w).on_input(ImageMessage::UrlWChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                        column![text("Height").size(11.0).color(p.muted), text_input("800", &self.url_h).on_input(ImageMessage::UrlHChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p))].spacing(4).width(Length::Fill),
                    ].spacing(8))
                    .push(checkbox(self.url_full_page).label("Tall full-page capture").on_toggle(ImageMessage::UrlFullPageToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(fmt_picker(vec!["png", "jpg", "webp", "pdf"], &self.opt_format));
            }
            ToolId::Ocr => {
                c = c
                    .push(text("Windows OCR language").size(11.0).color(p.muted))
                    .push(pick_list(self.ocr_langs.clone(), Some(self.ocr_lang.clone()), ImageMessage::OcrLangChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)));
                if !self.text_output.is_empty() {
                    c = c.push(row![
                        button(text(if self.copied_flash { "Copied!" } else { "Copy Text" }).size(12.0)).on_press(ImageMessage::CopyText(self.text_output.clone())).padding(Padding::from([6, 12])).style(theme::secondary_btn_style(p)),
                        button(text("Save .txt").size(12.0)).on_press(ImageMessage::SaveOcrTxt).padding(Padding::from([6, 12])).style(theme::secondary_btn_style(p)),
                    ].spacing(6));
                }
            }
            ToolId::RemoveBg => {
                c = c
                    .push(checkbox(self.rembg_solid).label("Solid background color (unchecked = transparent)").on_toggle(ImageMessage::RemoveBgSolidToggled).style(theme::checkbox_style(p)).text_size(12.0));
                if self.rembg_solid {
                    c = c
                        .push(text_input("#FFFFFF", &self.rembg_hex).on_input(ImageMessage::RemoveBgHexChanged).size(12.0).padding(Padding::from([6, 8])).style(theme::input_style(p)))
                        .push(text("Output format").size(11.0).color(p.muted))
                        .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
                }
            }
            ToolId::Upscale => {
                let scales: Vec<String> = ["2x", "4x"].iter().map(|s| s.to_string()).collect();
                c = c
                    .push(pick_list(scales, Some(self.upscale_scale.clone()), ImageMessage::UpscaleScaleChanged).text_size(12.0).padding(Padding::from([6, 10])).width(Length::Fill).style(theme::pick_style(p)).menu_style(theme::menu_style(p)))
                    .push(checkbox(self.upscale_anime).label("Anime / Illustration model").on_toggle(ImageMessage::UpscaleAnimeToggled).style(theme::checkbox_style(p)).text_size(12.0))
                    .push(fmt_picker(vec!["png", "jpg", "webp"], &self.opt_format));
            }
        }

        c = c.push(space::vertical().height(6)).push(
            button(text(if self.busy { "Working..." } else { run_label }).size(12.5))
                .on_press_maybe((!self.busy).then_some(ImageMessage::Run))
                .padding(Padding::from([9, 16]))
                .width(Length::Fill)
                .style(theme::primary_btn_style(p)),
        );

        container(c)
            .padding(14)
            .width(Length::Fill)
            .style(theme::card_style(p))
            .into()
    }
}
