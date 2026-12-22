//! How long the phases of a run take.

use std::time::{Duration, Instant};

use crate::report::Timings;

/// The phases of a run, as [`Timings`] reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Setup,
    Build,
    Baseline,
    Mutants,
    Audit,
    Effects,
    SourceMutants,
    Changes,
    Witnesses,
    Report,
}

/// Every moment from [`StageClock::start`] to [`StageClock::timings`] counts for the stage
/// entered last, so nothing is left out and nothing is counted twice.
pub(super) struct StageClock {
    stage: Stage,
    entered: Instant,
    spent: [Duration; Stage::Report as usize + 1],
}

impl StageClock {
    pub(super) fn start() -> Self {
        Self {
            stage: Stage::Setup,
            entered: Instant::now(),
            spent: Default::default(),
        }
    }

    /// A stage can be entered again: its times are added up.
    pub(super) fn enter(&mut self, stage: Stage) {
        self.enter_at(stage, Instant::now());
    }

    fn enter_at(&mut self, stage: Stage, now: Instant) {
        self.spent[self.stage as usize] += now.saturating_duration_since(self.entered);
        self.stage = stage;
        self.entered = now;
    }

    pub(super) fn timings(mut self) -> Timings {
        self.enter(self.stage);
        timings_of(&self.spent)
    }
}

fn timings_of(spent: &[Duration; Stage::Report as usize + 1]) -> Timings {
    // The total is that of the rounded numbers, so that they add up in the report.
    let millis = spent.map(|time| (time.as_secs_f64() * 1000.0).round());
    let seconds = |stage: Stage| millis[stage as usize] / 1000.0;
    Timings {
        setup_seconds: seconds(Stage::Setup),
        build_seconds: seconds(Stage::Build),
        baseline_seconds: seconds(Stage::Baseline),
        mutants_seconds: seconds(Stage::Mutants),
        audit_seconds: seconds(Stage::Audit),
        effects_seconds: seconds(Stage::Effects),
        source_mutants_seconds: seconds(Stage::SourceMutants),
        changes_seconds: seconds(Stage::Changes),
        witnesses_seconds: seconds(Stage::Witnesses),
        report_seconds: seconds(Stage::Report),
        total_seconds: millis.iter().sum::<f64>() / 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_moment_counts_for_the_stage_entered_last() {
        let mut clock = StageClock::start();
        let at = |ms| clock.entered + Duration::from_millis(ms);
        let steps = [
            (Stage::Build, at(10)),
            (Stage::Baseline, at(210)),
            (Stage::Mutants, at(1_210)),
            (Stage::Audit, at(1_215)),
            // Back to a stage that was left.
            (Stage::Mutants, at(1_255)),
            (Stage::Report, at(2_255)),
        ];
        for (stage, now) in steps {
            clock.enter_at(stage, now);
        }
        assert_eq!(
            timings_of(&clock.spent),
            Timings {
                setup_seconds: 0.01,
                build_seconds: 0.2,
                baseline_seconds: 1.0,
                mutants_seconds: 1.005,
                audit_seconds: 0.04,
                total_seconds: 2.255,
                ..Timings::default()
            }
        );
    }

    #[test]
    fn rounded_stages_add_up_to_the_total() {
        let mut spent = [Duration::ZERO; Stage::Report as usize + 1];
        for (index, time) in spent.iter_mut().enumerate() {
            *time = Duration::from_micros(400 + 100 * index as u64);
        }
        let timings = timings_of(&spent);
        let value = serde_json::to_value(timings).unwrap();
        let stages = value.as_object().unwrap();
        assert_eq!(stages.len(), spent.len() + 1);
        let sum: f64 = stages
            .iter()
            .filter(|(name, _)| *name != "total_seconds")
            .map(|(_, seconds)| seconds.as_f64().unwrap())
            .sum();
        assert!((sum - timings.total_seconds).abs() < 1e-9, "{value}");
        assert_eq!(timings.setup_seconds, 0.0);
        assert_eq!(timings.report_seconds, 0.001);
    }
}
