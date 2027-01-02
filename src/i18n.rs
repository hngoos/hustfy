use crate::image_tools::{ToolCategory, ToolId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    #[default]
    En,
    Vi,
}

impl Lang {
    pub fn from_code(s: &str) -> Self {
        if s.eq_ignore_ascii_case("vi") {
            Self::Vi
        } else {
            Self::En
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Vi => "vi",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Vi => "Tiếng Việt",
        }
    }

    #[inline]
    pub fn pick<'a>(self, en: &'a str, vi: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::Vi => vi,
        }
    }

    pub fn category_label(self, cat: ToolCategory) -> &'static str {
        match (self, cat) {
            (Self::En, c) => c.label(),
            (Self::Vi, ToolCategory::All) => "Tất cả",
            (Self::Vi, ToolCategory::Optimize) => "Tối ưu",
            (Self::Vi, ToolCategory::ResizeCrop) => "Cắt & Kích thước",
            (Self::Vi, ToolCategory::Edit) => "Chỉnh sửa",
            (Self::Vi, ToolCategory::PdfGif) => "PDF & GIF",
            (Self::Vi, ToolCategory::Utilities) => "Tiện ích",
            (Self::Vi, ToolCategory::AiOcr) => "AI & OCR",
        }
    }

    pub fn tool_title(self, id: ToolId) -> &'static str {
        match (self, id) {
            (Self::En, ToolId::Compress) => "Compress & Optimize",
            (Self::En, ToolId::ExifMetadata) => "EXIF Metadata",
            (Self::En, ToolId::Resize) => "Resize Image",
            (Self::En, ToolId::Crop) => "Crop Image",
            (Self::En, ToolId::RotateStraighten) => "Rotate & Straighten",
            (Self::En, ToolId::Combine) => "Combine Images",
            (Self::En, ToolId::TextWatermark) => "Text & Watermark",
            (Self::En, ToolId::ContrastDuotone) => "Contrast & Duotone",
            (Self::En, ToolId::BlurRedact) => "Blur / Redact",
            (Self::En, ToolId::ScreenshotBeautifier) => "Screenshot Frame",
            (Self::En, ToolId::PdfStudio) => "PDF Studio",
            (Self::En, ToolId::GifStudio) => "GIF Studio",
            (Self::En, ToolId::QrCode) => "QR Code",
            (Self::En, ToolId::Base64) => "Image ↔ Base64",
            (Self::En, ToolId::ColorPicker) => "Color Picker",
            (Self::En, ToolId::Compare) => "Compare Images",
            (Self::En, ToolId::Ocr) => "Image to Text",
            (Self::En, ToolId::RemoveBg) => "Remove Background",
            (Self::En, ToolId::Upscale) => "Upscale 2x / 4x",

            (Self::Vi, ToolId::Compress) => "Nén ảnh",
            (Self::Vi, ToolId::ExifMetadata) => "Thông tin EXIF",
            (Self::Vi, ToolId::Resize) => "Đổi kích thước",
            (Self::Vi, ToolId::Crop) => "Cắt ảnh",
            (Self::Vi, ToolId::RotateStraighten) => "Xoay & Căn thẳng",
            (Self::Vi, ToolId::Combine) => "Ghép ảnh",
            (Self::Vi, ToolId::TextWatermark) => "Chèn chữ & Logo",
            (Self::Vi, ToolId::ContrastDuotone) => "Chỉnh màu",
            (Self::Vi, ToolId::BlurRedact) => "Làm mờ / Che",
            (Self::Vi, ToolId::ScreenshotBeautifier) => "Khung ảnh chụp",
            (Self::Vi, ToolId::PdfStudio) => "Xử lý PDF",
            (Self::Vi, ToolId::GifStudio) => "Xử lý GIF",
            (Self::Vi, ToolId::QrCode) => "Tạo mã QR",
            (Self::Vi, ToolId::Base64) => "Ảnh ↔ Base64",
            (Self::Vi, ToolId::ColorPicker) => "Lấy mã màu",
            (Self::Vi, ToolId::Compare) => "So sánh ảnh",
            (Self::Vi, ToolId::Ocr) => "Nhận diện chữ",
            (Self::Vi, ToolId::RemoveBg) => "Tách nền AI",
            (Self::Vi, ToolId::Upscale) => "Nâng nét AI",
        }
    }

    pub fn tool_subtitle(self, id: ToolId) -> &'static str {
        match (self, id) {
            (Self::En, ToolId::Compress) => "Shrink JPG, PNG, WebP, GIF & SVG by quality or KB",
            (Self::En, ToolId::ExifMetadata) => "Inspect tags or strip camera/GPS data",
            (Self::En, ToolId::Resize) => "Exact pixels, percent or social presets",
            (Self::En, ToolId::Crop) => "Drag box with aspect lock or circle cut",
            (Self::En, ToolId::RotateStraighten) => "90° turns, flips and fine horizon leveling",
            (Self::En, ToolId::Combine) => "Join horizontally, vertically or in a grid",
            (Self::En, ToolId::TextWatermark) => "Text captions, logo stamp or 90s film date",
            (Self::En, ToolId::ContrastDuotone) => "Brightness, contrast, saturation & tone",
            (Self::En, ToolId::BlurRedact) => "Draw boxes to blur, pixelate or black out",
            (Self::En, ToolId::ScreenshotBeautifier) => "Gradients, shadow, padding & window dots",
            (Self::En, ToolId::PdfStudio) => "Merge images to PDF, render pages or extract embedded",
            (Self::En, ToolId::GifStudio) => "Create GIF from images/video or extract frames",
            (Self::En, ToolId::QrCode) => "Custom colors & export PNG/JPG/SVG/PDF",
            (Self::En, ToolId::Base64) => "Encode Data URL/HTML/CSS or decode back",
            (Self::En, ToolId::ColorPicker) => "HEX/RGB/HSL, palette & WCAG contrast",
            (Self::En, ToolId::Compare) => "Split slider, overlay & diff heatmap",
            (Self::En, ToolId::Ocr) => "Native offline Windows OCR (0 MB extra)",
            (Self::En, ToolId::RemoveBg) => "AI cutout (Fast 320px / HQ 1024px)",
            (Self::En, ToolId::Upscale) => "Real-ESRGAN Vulkan GPU upscaling",

            (Self::Vi, ToolId::Compress) => "Giảm dung lượng JPG, PNG, WebP, GIF và SVG",
            (Self::Vi, ToolId::ExifMetadata) => "Xem thông tin ảnh hoặc xóa GPS, máy ảnh",
            (Self::Vi, ToolId::Resize) => "Đổi kích thước theo pixel, % hoặc cỡ có sẵn",
            (Self::Vi, ToolId::Crop) => "Kéo khung khóa tỉ lệ hoặc cắt hình tròn",
            (Self::Vi, ToolId::RotateStraighten) => "Xoay 90°, lật hoặc căn thẳng ảnh nghiêng",
            (Self::Vi, ToolId::Combine) => "Ghép nhiều ảnh theo hàng, cột hoặc lưới",
            (Self::Vi, ToolId::TextWatermark) => "Thêm chữ, đóng dấu logo hoặc ngày kiểu phim",
            (Self::Vi, ToolId::ContrastDuotone) => "Chỉnh sáng, tương phản, bão hòa và tông màu",
            (Self::Vi, ToolId::BlurRedact) => "Khoanh vùng để làm mờ, che pixel hoặc tô đen",
            (Self::Vi, ToolId::ScreenshotBeautifier) => "Thêm nền gradient, đổ bóng, viền và nút cửa sổ",
            (Self::Vi, ToolId::PdfStudio) => "Gộp ảnh thành PDF, xuất trang hoặc tách ảnh gốc",
            (Self::Vi, ToolId::GifStudio) => "Tạo ảnh GIF từ ảnh/video hoặc tách từng khung",
            (Self::Vi, ToolId::QrCode) => "Tùy chỉnh màu và xuất PNG, JPG, SVG, PDF",
            (Self::Vi, ToolId::Base64) => "Đổi ảnh sang mã Base64 hoặc giải mã ngược lại",
            (Self::Vi, ToolId::ColorPicker) => "Xem HEX, RGB, HSL, bảng màu và độ tương phản",
            (Self::Vi, ToolId::Compare) => "So sánh trượt, chồng mờ và bản đồ khác biệt",
            (Self::Vi, ToolId::Ocr) => "Lấy chữ từ ảnh offline bằng Windows OCR",
            (Self::Vi, ToolId::RemoveBg) => "Tách nền tự động bằng AI (Fast / HQ)",
            (Self::Vi, ToolId::Upscale) => "Phóng to và làm nét ảnh bằng GPU",
        }
    }
}

/// Converts raw OS / IO / media errors into concise, user-friendly localized messages.
/// Never leaks raw Windows `(os error N)` codes or signed URLs to the user.
pub fn friendly_error(lang: Lang, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return lang
            .pick("Something went wrong. Please try again.", "Đã xảy ra lỗi. Vui lòng thử lại.")
            .to_string();
    }
    let low = trimmed.to_ascii_lowercase();

    // Missing source file / deleted mid-edit
    if low.contains("os error 2")
        || low.contains("cannot find the file specified")
        || low.contains("no such file or directory")
        || low.contains("source file no longer exists")
        || low.contains("source file was deleted")
        || low.contains("tệp nguồn đã bị xóa")
    {
        return lang
            .pick(
                "Source file was deleted or moved. Please choose the file again.",
                "Tệp nguồn đã bị xóa hoặc di chuyển. Vui lòng chọn lại tệp.",
            )
            .to_string();
    }

    // Missing directory / disconnected drive
    if low.contains("os error 3")
        || low.contains("cannot find the path specified")
        || low.contains("output folder not found")
        || low.contains("drive disconnected")
    {
        return lang
            .pick(
                "Folder not found or drive disconnected. Check your output folder.",
                "Không tìm thấy thư mục hoặc ổ đĩa đã ngắt kết nối. Hãy kiểm tra lại thư mục lưu.",
            )
            .to_string();
    }

    // Permission denied
    if low.contains("os error 5")
        || low.contains("access is denied")
        || low.contains("permission denied")
    {
        return lang
            .pick(
                "Access denied. The file may be in use or the folder is read-only.",
                "Không có quyền truy cập. Tệp có thể đang được mở hoặc thư mục chỉ cho đọc.",
            )
            .to_string();
    }

    // Disk full
    if low.contains("os error 112")
        || low.contains("not enough space on the disk")
        || low.contains("no space left on device")
        || low.contains("disk full")
    {
        return lang
            .pick(
                "Not enough disk space. Free up space and try again.",
                "Ổ đĩa không đủ dung lượng trống. Hãy dọn bớt và thử lại.",
            )
            .to_string();
    }

    // Strip any accidental signed query URLs before fallback display
    if low.contains("error sending request for url")
        || low.contains("dns error")
        || low.contains("no such host is known")
        || low.contains("os error 11001")
        || low.contains("connection reset")
        || low.contains("connection refused")
    {
        return lang
            .pick(
                "Network error. Check your internet connection and try again.",
                "Lỗi mạng. Hãy kiểm tra kết nối Internet và thử lại.",
            )
            .to_string();
    }

    if low.contains("timed out") || low.contains("timeout") {
        return lang
            .pick(
                "The operation timed out. Please try again.",
                "Thao tác quá thời gian chờ. Vui lòng thử lại.",
            )
            .to_string();
    }

    if low.contains("pdfium.dll not found") {
        return lang
            .pick(
                "PDF engine (pdfium.dll) is missing in Hustfy tools\\pdfium folder.",
                "Thiếu bộ đọc PDF (pdfium.dll) trong thư mục tools\\pdfium của Hustfy.",
            )
            .to_string();
    }

    if low.contains("video has no audio track") || low.contains("no audio stream") {
        return lang
            .pick(
                "This video has no audio track.",
                "Video này không có âm thanh.",
            )
            .to_string();
    }

    if low.contains("no video stream") || low.contains("has no video track") {
        return lang
            .pick(
                "This file has no video track.",
                "Tệp này không có luồng hình ảnh video.",
            )
            .to_string();
    }

    if low.contains("password-protected") {
        return lang
            .pick(
                "This file is password-protected. Remove the password and try again.",
                "Tệp đang đặt mật khẩu. Hãy gỡ mật khẩu trước khi xử lý.",
            )
            .to_string();
    }

    if low.contains("hq model") && low.contains("not installed") {
        return lang
            .pick(
                "HQ AI model is not installed yet. Click Update AI to download it.",
                "Mô hình AI HQ chưa được cài. Hãy bấm Cài đặt / Cập nhật AI để tải về.",
            )
            .to_string();
    }

    if low.contains("ffmpeg not installed") || low.contains("ffmpeg is not installed") {
        return lang
            .pick(
                "FFmpeg is not installed. Install it in Settings → Updates.",
                "Chưa cài FFmpeg. Hãy cài đặt trong Cài đặt → Cập nhật.",
            )
            .to_string();
    }

    if low.contains("microsoft office or libreoffice is required") {
        return lang
            .pick(
                "Microsoft Office or LibreOffice is required to convert this document.",
                "Cần có Microsoft Office hoặc LibreOffice để chuyển đổi tài liệu này.",
            )
            .to_string();
    }

    if low.contains("result file no longer exists") {
        return lang
            .pick(
                "The result file was deleted or moved.",
                "Tệp kết quả đã bị xóa hoặc di chuyển.",
            )
            .to_string();
    }

    if low.contains("overlay image") && low.contains("missing") {
        return lang
            .pick(
                "The overlay image file was deleted or moved.",
                "Tệp ảnh logo/chèn thêm đã bị xóa hoặc di chuyển.",
            )
            .to_string();
    }

    if low.contains("cut-out removes the entire video") || low.contains("cut out removes the entire") {
        return lang
            .pick(
                "Cut out removes the entire video. Leave at least 0.1s.",
                "Vùng cắt bỏ đã chọn toàn bộ video. Hãy chừa lại ít nhất 0.1 giây.",
            )
            .to_string();
    }

    if low.contains("selected file type is not supported") {
        return lang
            .pick(
                "Selected file type is not supported in this mode.",
                "Định dạng tệp không phù hợp với chế độ đang chọn.",
            )
            .to_string();
    }

    trimmed.to_string()
}

/// Maps short download/convert/video status stages to Vietnamese when needed.
pub fn localize_stage(lang: Lang, stage: &str) -> String {
    if lang == Lang::En {
        return stage.to_string();
    }
    let s = stage.trim();
    // Preserve optional playlist prefix like "[1/3] Merging..."
    let (prefix, rest) = if s.starts_with('[') {
        if let Some(end) = s.find("] ") {
            (&s[..end + 2], s[end + 2..].trim())
        } else {
            ("", s)
        }
    } else {
        ("", s)
    };
    let vi_rest: String = match rest {
        "Starting…" | "Starting..." => "Đang bắt đầu…".into(),
        "Preparing..." | "Preparing…" => "Đang chuẩn bị…".into(),
        "Downloading..." | "Downloading…" => "Đang tải xuống…".into(),
        "Extracting..." | "Extracting…" => "Đang giải nén…".into(),
        "Extracting audio..." => "Đang tách âm thanh…".into(),
        "Downloading video..." => "Đang tải video…".into(),
        "Downloading audio..." => "Đang tải âm thanh…".into(),
        "Merging..." => "Đang ghép luồng…".into(),
        "Waiting for network..." => "Đang chờ mạng…".into(),
        "Cancelling..." | "Cancelling…" => "Đang hủy…".into(),
        "Finding latest release..." => "Đang tìm bản mới nhất…".into(),
        "Analyzing motion…" | "Analyzing motion..." => "Đang phân tích chuyển động…".into(),
        "Fast copy…" | "Fast copy..." => "Sao chép nhanh…".into(),
        "Exporting…" | "Exporting..." => "Đang xuất video…".into(),
        "Exporting (CPU)…" | "Exporting (CPU)..." => "Đang xuất video (CPU)…".into(),
        "Exporting GIF…" | "Exporting GIF..." => "Đang xuất ảnh GIF…".into(),
        "Extracting MP3…" | "Extracting MP3..." => "Đang tách MP3…".into(),
        "Done" => "Hoàn tất".into(),
        "Tracing SVG…" | "Tracing SVG..." => "Đang dựng vector SVG…".into(),
        "Packing archive…" | "Packing archive..." => "Đang nén lưu trữ…".into(),
        "Converting document…" | "Converting document..." => "Đang chuyển đổi tài liệu…".into(),
        "Converting…" | "Converting..." => "Đang chuyển đổi…".into(),
        _ => {
            if let Some(r) = rest.strip_prefix("Converting to ").and_then(|x| x.strip_suffix("...")) {
                format!("Đang chuyển sang {}…", r)
            } else if let Some(r) = rest.strip_prefix("Encoding ").and_then(|x| x.strip_suffix("...")) {
                format!("Đang mã hóa {}…", r)
            } else {
                rest.to_string()
            }
        }
    };
    if prefix.is_empty() {
        vi_rest
    } else {
        format!("{}{}", prefix, vi_rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v230_friendly_error_en_vi() {
        for raw in [
            "Failed to open image: The system cannot find the file specified. (os error 2)",
            "Could not create folder (os error 3)",
            "Access is denied. (os error 5)",
            "There is not enough space on the disk. (os error 112)",
        ] {
            let en = friendly_error(Lang::En, raw);
            let vi = friendly_error(Lang::Vi, raw);
            assert!(!en.is_empty() && !en.contains("os error"), "en={}", en);
            assert!(!vi.is_empty() && !vi.contains("os error"), "vi={}", vi);
            assert_ne!(en, vi, "expected distinct EN/VI messages for {}", raw);
        }
    }
}
