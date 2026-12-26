use std::sync::Arc;

use crate::app::App;

pub struct Scanner {
    pub app: Arc<App>,
}

#[derive(Debug, Default)]
pub struct ScanSummary;
