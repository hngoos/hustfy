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
            (Self::Vi, ToolCategory::ResizeCrop) => "Kích thước",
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
            (Self::En, ToolId::ImagesToPdf) => "Merge Images to PDF",
            (Self::En, ToolId::PdfImages) => "PDF Images",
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
            (Self::Vi, ToolId::ImagesToPdf) => "Gộp ảnh ra PDF",
            (Self::Vi, ToolId::PdfImages) => "Tách ảnh từ PDF",
            (Self::Vi, ToolId::GifStudio) => "Xử lý GIF",
            (Self::Vi, ToolId::QrCode) => "Tạo mã QR",
            (Self::Vi, ToolId::Base64) => "Ảnh ↔ Base64",
            (Self::Vi, ToolId::ColorPicker) => "Lấy mã màu",
            (Self::Vi, ToolId::Compare) => "So sánh ảnh",
            (Self::Vi, ToolId::Ocr) => "Nhận diện chữ",
            (Self::Vi, ToolId::RemoveBg) => "Tách nền AI",
            (Self::Vi, ToolId::Upscale) => "Phóng nét AI",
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
            (Self::En, ToolId::ImagesToPdf) => "Combine ordered images into one PDF",
            (Self::En, ToolId::PdfImages) => "Render pages at 150–300 DPI or extract embedded",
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
            (Self::Vi, ToolId::BlurRedact) => "Khoanh vùng để làm mờ, ghép ô hoặc tô đen",
            (Self::Vi, ToolId::ScreenshotBeautifier) => "Thêm nền gradient, đổ bóng, viền và nút cửa sổ",
            (Self::Vi, ToolId::ImagesToPdf) => "Gộp nhiều ảnh thành một tệp PDF",
            (Self::Vi, ToolId::PdfImages) => "Xuất trang PDF ra ảnh hoặc tách ảnh gốc",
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
