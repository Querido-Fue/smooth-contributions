//! Cumulative per-app transfer counters. A snapshot can be skipped without losing a sample.
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    /// Session-local key shared by all processes running the same executable.
    pub id: u64,
    pub pid: u32,
    pub created: u64,
    pub path: String,
    pub down: u64,
    pub up: u64,
    pub active: bool,
}
impl Program {
    pub fn total(&self) -> u64 {
        self.down.saturating_add(self.up)
    }
}

#[derive(Default)]
pub struct Ledger(HashMap<String, Program>);
impl Ledger {
    pub fn sample(&mut self, transfers: impl Iterator<Item = Program>) -> Vec<Program> {
        for p in self.0.values_mut() {
            p.active = false;
        }
        for t in transfers {
            let key = if t.path.is_empty() { format!("pid:{}:{}", t.pid, t.created) } else { t.path.to_lowercase() };
            let id = self.0.len() as u64 + 1;
            let p = self.0.entry(key).or_insert_with(|| Program { id, path: t.path, ..Default::default() });
            // Only a live representative from this sample can be the active process.
            if !p.active || t.pid < p.pid {
                (p.pid, p.created) = (t.pid, t.created);
            }
            p.active = true;
            p.down = p.down.saturating_add(t.down);
            p.up = p.up.saturating_add(t.up);
        }
        let mut rows: Vec<_> = self.0.values().cloned().collect();
        rows.sort_by(|a, b| b.total().cmp(&a.total()).then_with(|| a.path.cmp(&b.path)).then(a.id.cmp(&b.id)));
        rows
    }
}

pub fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m {}s", seconds / 3600, seconds / 60 % 60, seconds % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sums_both_directions_keeps_idle_programs_and_ranks_by_total() {
        let mut table = Ledger::default();
        let p = |pid, path: &str, down, up| Program { pid, path: path.into(), down, up, ..Default::default() };
        let rows = table.sample([p(17, "One", 125, 0), p(10, "one", 15, 25), p(16, "two", 35, 170)].into_iter());
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].pid, rows[1].pid, rows[1].down, rows[1].up), (16, 10, 140, 25));
        let later = table.sample([p(43, "ONE", 70, 42)].into_iter());
        assert_eq!(later[0].id, rows[1].id);
        assert_eq!((later[0].total(), later[0].pid), (277, 43));
        assert!(later[0].active && !later[1].active);
        let paused = table.sample(std::iter::empty());
        assert_eq!(paused[0].total(), 277);
        assert!(paused.iter().all(|p| !p.active));
    }
    #[test]
    fn display_measurement_time_without_leading_zeros() {
        for (t, expected) in [(4, "4s"), (60, "1m 0s"), (63, "1m 3s"), (3600, "1h 0m 0s"), (7386, "2h 3m 6s")] {
            assert_eq!(duration(t), expected);
        }
    }
}
