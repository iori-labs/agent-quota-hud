//! Source-independent usage snapshot shared by all three monitored clients.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub timestamp: i64,
    pub input: i64,
    pub cached: i64,
    pub uncached: i64,
    pub output: i64,
    pub reasoning: i64,
    pub task_input: i64,
    pub task_cached: i64,
    pub task_uncached: i64,
    pub task_output: i64,
    pub task_cache_write_30m: i64,
    pub task_cache_write_5m: i64,
    pub task_cache_write_1h: i64,
    pub call_total: i64,
    pub task_total: i64,
    pub context_percent: f64,
    pub context_window: i64,
    pub model: String,
    pub workspace: String,
    pub active_tasks: usize,
    pub allowance_at: Option<i64>,
    pub weekly_remaining: Option<f64>,
    pub five_hour_remaining: Option<f64>,
    pub cost_usd: Option<f64>,
    pub average_tps: Option<f64>,
    pub average_tps_samples: usize,
    pub average_tps_at: i64,
    pub average_tps_basis: &'static str,
}

impl Snapshot {
    pub fn accounting_ok(&self) -> bool {
        self.cached + self.uncached == self.input && self.input + self.output == self.call_total
    }
}
