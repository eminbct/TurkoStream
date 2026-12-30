//! An affine time map for one edition of a continuous scene or recording.
//! Inputs are independently matched media positions, in seconds. Fit separate
//! windows when an edit or a long gap divides the evidence.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub source: f64,
    pub target: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitError {
    InvalidInput,
    InsufficientEvidence,
    ConflictingEvidence,
    UnsupportedGap,
}

/// Descriptive evidence, counted after deduplicating identical anchors.
#[derive(Clone, Copy, Debug)]
pub struct Evidence {
    pub matched: usize,
    pub rejected: usize,
    /// Largest absolute target-time residual among retained anchors, in seconds.
    pub max_error: f64,
}

#[derive(Debug)]
pub struct Timeline {
    rate: f64,
    first: Anchor,
    last: Anchor,
    // Open interval around the one rejected interior match, in both clocks.
    gap: Option<(Anchor, Anchor)>,
    evidence: Evidence,
}

impl Timeline {
    /// Fit one window. `tolerance` is the maximum target error in seconds.
    /// `max_gap` bounds spacing between successive retained source anchors.
    /// Both limits must be finite and positive. An exact duplicate gets one vote.
    ///
    /// Prefer a constant offset. Accept drift only when the offset changes in
    /// the same direction across two independently observed subintervals.
    /// A single isolated bad match may be removed if at least four remain and
    /// the exclusion is unambiguous. Conflicting edits need separate windows.
    pub fn fit(anchors: &[Anchor], tolerance: f64, max_gap: f64) -> Result<Self, FitError> {
        if !tolerance.is_finite() || tolerance <= 0.0 || !max_gap.is_finite() || max_gap <= 0.0 {
            return Err(FitError::InvalidInput);
        }
        if anchors
            .iter()
            .any(|p| !valid_time(p.source) || !valid_time(p.target))
        {
            return Err(FitError::InvalidInput);
        }
        let mut points = anchors.to_vec();
        points.sort_unstable_by(|a, b| a.source.total_cmp(&b.source));
        points.dedup();
        if points.len() < 3 {
            return Err(FitError::InsufficientEvidence);
        }
        if points.windows(2).any(|w| w[0].source == w[1].source) {
            return Err(FitError::ConflictingEvidence);
        }
        if points
            .windows(2)
            .any(|w| w[1].source - w[0].source > max_gap)
        {
            return Err(FitError::UnsupportedGap);
        }
        let fit = |skip| fit_window(&points, skip, tolerance, max_gap);
        match fit(None) {
            Err(FitError::ConflictingEvidence) if points.len() >= 5 => {}
            result => return result,
        }

        // If both ends are good, their chord predicts every good interior
        // anchor to within twice the measurement error. A sole violation
        // identifies the only possible interior exclusion. With two or more
        // violations only an endpoint exclusion could work.
        let end = points.len() - 1;
        let first = points[0];
        let last = points[end];
        let slope = (last.target - first.target) / (last.source - first.source);
        let miss =
            |p: Anchor| (slope.mul_add(p.source - first.source, first.target) - p.target).abs();
        let mut violations = (1..end).filter(|&i| miss(points[i]) > 2.0 * tolerance);
        let Some(interior) = violations.next() else {
            return Err(FitError::ConflictingEvidence);
        };
        let sole = violations.next().is_none().then_some(interior);
        let mut solution = None;
        for skip in [Some(0), sole, Some(end)].into_iter().flatten() {
            if let Ok(map) = fit(Some(skip)) {
                // Excluding an observation still explained by the fit would
                // manufacture independent evidence for the new model.
                let p = points[skip];
                if (map.target_at(p.source) - p.target).abs() <= tolerance || solution.is_some() {
                    return Err(FitError::ConflictingEvidence);
                }
                solution = Some(map);
            }
        }
        solution.ok_or(FitError::ConflictingEvidence)
    }

    /// Target seconds per source second.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Intercept of the fitted line in target seconds. Conversions are bounded.
    pub fn offset(&self) -> f64 {
        (-self.rate).mul_add(self.first.source, self.first.target)
    }

    pub fn evidence(&self) -> Evidence {
        self.evidence
    }

    fn target_at(&self, time: f64) -> f64 {
        self.rate
            .mul_add(time - self.first.source, self.first.target)
    }

    /// Interpolate inside the supported source window, excluding any suspect gap.
    pub fn forward(&self, time: f64) -> Option<f64> {
        if !(self.first.source..=self.last.source).contains(&time)
            || self
                .gap
                .is_some_and(|(a, b)| time > a.source && time < b.source)
        {
            return None;
        }
        Some(self.target_at(time))
    }

    /// Invert the same supported window on the fitted target clock.
    pub fn inverse(&self, time: f64) -> Option<f64> {
        if !(self.first.target..=self.last.target).contains(&time) {
            return None;
        }
        let (lo, hi) = match self.gap {
            Some((a, _)) if time <= a.target => (self.first.source, a.source),
            Some((_, b)) if time >= b.target => (b.source, self.last.source),
            Some(_) => return None,
            None => (self.first.source, self.last.source),
        };
        Some(((time - self.first.target) / self.rate + self.first.source).clamp(lo, hi))
    }
}

fn valid_time(time: f64) -> bool {
    time.is_finite() && time >= 0.0
}

fn fit_window(
    points: &[Anchor],
    skip: Option<usize>,
    tol: f64,
    max_gap: f64,
) -> Result<Timeline, FitError> {
    let retained = || {
        points
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (Some(i) != skip).then_some(*p))
    };
    let first = retained().next().unwrap();
    let last = retained().next_back().unwrap();
    let span = last.source - first.source;
    let delta = |p: Anchor| (p.target - first.target) - (p.source - first.source);
    let (mut lo, mut hi) = (0.0_f64, 0.0_f64);
    let mut previous = first;
    for p in retained().skip(1) {
        if p.target <= previous.target {
            return Err(FitError::ConflictingEvidence);
        }
        if p.source - previous.source > max_gap {
            return Err(FitError::UnsupportedGap);
        }
        let d = delta(p);
        lo = lo.min(d);
        hi = hi.max(d);
        previous = p;
    }
    if span <= 4.0 * tol || last.target - first.target <= 4.0 * tol {
        return Err(FitError::InsufficientEvidence);
    }
    let rate = if hi - lo <= 2.0 * tol {
        1.0
    } else {
        let change = delta(last);
        // Two observations at opposite ends could equally describe a cut.
        let confirmed = retained().any(|p| {
            let fraction = (p.source - first.source) / span;
            let left = delta(p) * change.signum();
            let right = change.abs() - left;
            (0.25..=0.75).contains(&fraction) && left > 2.0 * tol && right > 2.0 * tol
        });
        if !confirmed {
            return Err(FitError::ConflictingEvidence);
        }
        let rate = (last.target - first.target) / span;
        (lo, hi) = (0.0, 0.0);
        for p in retained() {
            let residual = (-rate).mul_add(p.source - first.source, p.target - first.target);
            lo = lo.min(residual);
            hi = hi.max(residual);
        }
        rate
    };
    // For this slope the midpoint of the residual extremes minimizes the
    // maximum absolute error. Media times also impose a nonnegative start.
    let start = (first.target + f64::midpoint(lo, hi)).max(0.0);
    let project = |source| Anchor {
        source,
        target: rate.mul_add(source - first.source, start),
    };
    let last = project(last.source);
    if !rate.is_finite()
        || rate <= 0.0
        || !valid_time(start)
        || !valid_time(last.target)
        || last.target <= start
        || !(-rate).mul_add(first.source, start).is_finite()
    {
        return Err(FitError::InvalidInput);
    }
    let max_error = retained()
        .map(|p| (project(p.source).target - p.target).abs())
        .fold(0.0, f64::max);
    if max_error > tol {
        return Err(FitError::ConflictingEvidence);
    }
    let gap = skip
        .filter(|&i| i > 0 && i + 1 < points.len())
        .map(|i| (project(points[i - 1].source), project(points[i + 1].source)));
    let rejected = usize::from(skip.is_some());
    Ok(Timeline {
        rate,
        first: project(first.source),
        last,
        gap,
        evidence: Evidence {
            matched: points.len() - rejected,
            rejected,
            max_error,
        },
    })
}
