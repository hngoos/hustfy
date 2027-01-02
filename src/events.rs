use crate::converter::ConverterJob;
use crate::downloader::DownloadItem;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum CoreEvent {
    DownloadUpdated(DownloadItem),
    ConverterUpdated(ConverterJob),
    UpdateProgress(f32),
    ToolInstallProgress {
        name: String,
        progress: f32,
        stage: String,
    },
    ImageBatchProgress {
        session: u64,
        done: usize,
        total: usize,
        current: String,
    },
    VideoExportProgress {
        session: u64,
        pct: f32,
        stage: String,
    },
    TrayShowWindow,
    TrayQuit,
}

pub type EventTx = UnboundedSender<CoreEvent>;
