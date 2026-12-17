//! Frame timing statistics for the capture probe.

#[derive(Debug, Default)]
pub struct FrameStats {
    pub frames: u64,
    pub bytes: u64,
    /// Time spent in `Frame::buffer()` (GPU→staging copy + map), nanoseconds.
    pub map_ns: Vec<u64>,
    /// Time spent copying the mapped frame into a contiguous CPU buffer, ns.
    pub copy_ns: Vec<u64>,
    /// Inter-frame arrival intervals, ns.
    pub gap_ns: Vec<u64>,
    pub last_arrival_ns: Option<u64>,
    pub first_arrival_ns: Option<u64>,
    pub texture_accessible: bool,
    pub width: u32,
    pub height: u32,
    pub color_format: String,
}

impl FrameStats {
    pub fn record(&mut self, now_ns: u64, map_ns: u64, copy_ns: u64, bytes: u64) {
        self.frames += 1;
        self.bytes += bytes;
        self.map_ns.push(map_ns);
        self.copy_ns.push(copy_ns);
        if let Some(prev) = self.last_arrival_ns {
            self.gap_ns.push(now_ns.saturating_sub(prev));
        } else {
            self.first_arrival_ns = Some(now_ns);
        }
        self.last_arrival_ns = Some(now_ns);
    }

    pub fn summary(&self) -> Summary {
        let mut map = self.map_ns.clone();
        let mut copy = self.copy_ns.clone();
        let mut gaps = self.gap_ns.clone();
        map.sort_unstable();
        copy.sort_unstable();
        gaps.sort_unstable();
        Summary {
            frames: self.frames,
            width: self.width,
            height: self.height,
            color_format: self.color_format.clone(),
            texture_accessible: self.texture_accessible,
            duration_s: self
                .first_arrival_ns
                .zip(self.last_arrival_ns)
                .map(|(a, b)| (b - a) as f64 / 1e9)
                .unwrap_or(0.0),
            fps: match self.first_arrival_ns.zip(self.last_arrival_ns) {
                Some((a, b)) if b > a && self.frames > 1 => {
                    (self.frames - 1) as f64 / ((b - a) as f64 / 1e9)
                }
                _ => 0.0,
            },
            map_avg_us: avg(&map),
            map_p50_us: pct(&map, 0.50),
            map_p95_us: pct(&map, 0.95),
            map_max_us: self.map_ns.iter().copied().max().unwrap_or(0) as f64 / 1000.0,
            copy_avg_us: avg(&copy),
            copy_p95_us: pct(&copy, 0.95),
            copy_max_us: self.copy_ns.iter().copied().max().unwrap_or(0) as f64 / 1000.0,
            gap_p95_ms: pct(&gaps, 0.95) / 1000.0,
            gap_max_ms: gaps.last().copied().unwrap_or(0) as f64 / 1_000_000.0,
            mib_per_s: self.bytes as f64
                / 1024.0
                / 1024.0
                / match self.first_arrival_ns.zip(self.last_arrival_ns) {
                    Some((a, b)) if b > a => (b - a) as f64 / 1e9,
                    _ => 1.0,
                },
        }
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub color_format: String,
    pub texture_accessible: bool,
    pub duration_s: f64,
    pub fps: f64,
    pub map_avg_us: f64,
    pub map_p50_us: f64,
    pub map_p95_us: f64,
    pub map_max_us: f64,
    pub copy_avg_us: f64,
    pub copy_p95_us: f64,
    pub copy_max_us: f64,
    pub gap_p95_ms: f64,
    pub gap_max_ms: f64,
    pub mib_per_s: f64,
}

fn avg(v: &[u64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.iter().sum::<u64>() as f64 / v.len() as f64 / 1000.0
}

fn pct(v: &[u64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let idx = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[idx.min(v.len() - 1)] as f64 / 1000.0
}

impl Summary {
    pub fn print(&self) {
        println!("capture summary");
        println!("  frames        : {}", self.frames);
        println!("  resolution    : {}x{}", self.width, self.height);
        println!("  format        : {}", self.color_format);
        println!("  duration      : {:.2} s", self.duration_s);
        println!("  fps           : {:.1}", self.fps);
        println!(
            "  raw texture   : {}",
            if self.texture_accessible {
                "accessible in callback"
            } else {
                "not accessible"
            }
        );
        println!(
            "  buffer()      : avg {:.2} ms  p50 {:.2} ms  p95 {:.2} ms  max {:.2} ms",
            self.map_avg_us / 1000.0,
            self.map_p50_us / 1000.0,
            self.map_p95_us / 1000.0,
            self.map_max_us / 1000.0
        );
        println!(
            "  memcpy        : avg {:.2} ms  p95 {:.2} ms  max {:.2} ms",
            self.copy_avg_us / 1000.0,
            self.copy_p95_us / 1000.0,
            self.copy_max_us / 1000.0
        );
        println!(
            "  frame gap     : p95 {:.2} ms  max {:.2} ms",
            self.gap_p95_ms, self.gap_max_ms
        );
        println!("  throughput    : {:.0} MiB/s", self.mib_per_s);
    }
}
