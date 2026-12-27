use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransferProgressValues {
    pub uploaded_bytes: u64,
    pub total_bytes: u64,
    pub fraction: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareStage {
    Scanning,
    Archiving,
    Copying,
    Control,
}

#[derive(Debug, Clone)]
pub struct PrepareProgress {
    pub stage: PrepareStage,
    pub processed_files: usize,
    pub processed_bytes: u64,
    pub excluded_count: usize,
}

/// Combines real per-file upload callbacks using byte weighting, including the control file.
pub struct TransferByteProgress {
    state: Mutex<ProgressState>,
    total_bytes: u64,
}

struct ProgressState {
    file_sizes: Vec<u64>,
    file_fractions: Vec<f64>,
    weighted_total: f64,
}

impl TransferByteProgress {
    pub fn new(file_sizes: Vec<u64>) -> Self {
        let total_bytes = file_sizes.iter().fold(0u64, |acc, &sz| acc.saturating_add(sz));
        let weighted_total = file_sizes.iter().map(|&sz| sz as f64).sum::<f64>();
        let len = file_sizes.len();
        Self {
            state: Mutex::new(ProgressState {
                file_sizes,
                file_fractions: vec![0.0; len],
                weighted_total,
            }),
            total_bytes,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn update(&self, file_index: Option<usize>, fraction: f64) -> TransferProgressValues {
        let mut guard = self.state.lock().unwrap();
        if let Some(idx) = file_index {
            if idx < guard.file_fractions.len() && fraction.is_finite() {
                let clamped = fraction.clamp(0.0, 1.0);
                if clamped > guard.file_fractions[idx] {
                    guard.file_fractions[idx] = clamped;
                }
            }
        }
        if guard.weighted_total <= 0.0 {
            let done = !guard.file_fractions.is_empty()
                && guard.file_fractions.iter().all(|&f| (f - 1.0).abs() < f64::EPSILON);
            return TransferProgressValues {
                uploaded_bytes: 0,
                total_bytes: 0,
                fraction: if done { 1.0 } else { 0.0 },
            };
        }

        let uploaded: f64 = guard
            .file_sizes
            .iter()
            .zip(guard.file_fractions.iter())
            .map(|(&sz, &f)| (sz as f64) * f)
            .sum();
        let all_done = guard
            .file_sizes
            .iter()
            .zip(guard.file_fractions.iter())
            .all(|(&sz, &f)| sz == 0 || f >= 1.0);
        let combined = if all_done {
            1.0
        } else {
            (uploaded / guard.weighted_total).clamp(0.0, 0.999999)
        };
        let uploaded_bytes = if all_done {
            self.total_bytes
        } else {
            (uploaded as u64).min(self.total_bytes)
        };

        TransferProgressValues {
            uploaded_bytes,
            total_bytes: self.total_bytes,
            fraction: combined,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_weighted_progress_is_monotonic() {
        let tracker = TransferByteProgress::new(vec![900, 100]);
        assert_eq!(tracker.total_bytes(), 1000);
        let p1 = tracker.update(Some(0), 0.5);
        assert_eq!(p1.uploaded_bytes, 450);
        assert!((p1.fraction - 0.45).abs() < 1e-6);
        let p2 = tracker.update(Some(0), 0.2); // lower value must not regress
        assert_eq!(p2.uploaded_bytes, 450);
        let p3 = tracker.update(Some(0), 1.0);
        assert_eq!(p3.uploaded_bytes, 900);
        let p4 = tracker.update(Some(1), 1.0);
        assert_eq!(p4.uploaded_bytes, 1000);
        assert_eq!(p4.fraction, 1.0);
    }
}
