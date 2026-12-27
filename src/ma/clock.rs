//! The time filter of the Sendspin protocol: how the server's clock relates
//! to ours. Sound is sent with the time it was recorded at, in the server's
//! time.
//!
//! It is the two-dimensional Kalman filter of the specification, with its
//! recommended parameters.

const DRIFT_PROCESS_STD_DEV: f64 = 1e-11;
const FORGET_FACTOR: f64 = 2.0;
const ADAPTIVE_CUTOFF: f64 = 3.0;
const MIN_SAMPLES: u32 = 100;
const DRIFT_SIGNIFICANCE: f64 = 2.0;
const MAX_ERROR_SCALE: f64 = 0.5;

/// One exchange of `client/time` and `server/time`, in microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measurement {
    /// The server's clock minus ours.
    pub offset: i64,
    /// Half of the round trip: how wrong `offset` can be at most.
    pub max_error: i64,
    /// When the answer arrived, by our clock.
    pub at: i64,
}

impl Measurement {
    /// Sent and received by our clock, and in between by the server's.
    pub fn new(sent: i64, server_received: i64, server_sent: i64, received: i64) -> Self {
        Measurement {
            offset: ((server_received - sent) + (server_sent - received)) / 2,
            max_error: ((received - sent) - (server_sent - server_received)) / 2,
            at: received,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TimeFilter {
    offset: f64,
    drift: f64,
    offset_variance: f64,
    covariance: f64,
    drift_variance: f64,
    last_update: i64,
    count: u32,
    use_drift: bool,
}

impl TimeFilter {
    pub fn is_synchronized(&self) -> bool {
        self.count >= 1
    }

    pub fn update(&mut self, m: Measurement) {
        if m.at <= self.last_update || m.max_error <= 0 {
            return;
        }
        let dt = (m.at - self.last_update) as f64;
        self.last_update = m.at;
        let measured = m.offset as f64;
        let max_error = m.max_error as f64;
        let noise = (MAX_ERROR_SCALE * max_error).powi(2);
        match self.count {
            0 => {
                self.offset = measured;
                self.offset_variance = noise;
                self.count = 1;
                return;
            }
            1 => {
                self.drift = (measured - self.offset) / dt;
                self.drift_variance = (self.offset_variance + noise) / (dt * dt);
                self.offset = measured;
                self.offset_variance = noise;
                self.count = 2;
                return;
            }
            _ => {}
        }
        let offset = self.offset + self.drift * dt;
        let mut p_oo = self.offset_variance + 2.0 * self.covariance * dt + self.drift_variance * dt * dt;
        let mut p_od = self.covariance + self.drift_variance * dt;
        let mut p_dd = self.drift_variance + DRIFT_PROCESS_STD_DEV.powi(2) * dt;
        let residual = measured - offset;
        if self.count < MIN_SAMPLES {
            self.count += 1;
        } else if residual.abs() > ADAPTIVE_CUTOFF * max_error {
            let forget = FORGET_FACTOR * FORGET_FACTOR;
            p_oo *= forget;
            p_od *= forget;
            p_dd *= forget;
        }
        let total = p_oo + noise;
        let gain_offset = p_oo / total;
        let gain_drift = p_od / total;
        self.offset = offset + gain_offset * residual;
        self.drift += gain_drift * residual;
        self.offset_variance = p_oo - gain_offset * p_oo;
        self.covariance = p_od - gain_drift * p_oo;
        self.drift_variance = p_dd - gain_drift * p_od;
        self.use_drift = self.drift * self.drift > DRIFT_SIGNIFICANCE.powi(2) * self.drift_variance;
    }

    /// The server's time at `ours`.
    pub fn server_time(&self, ours: i64) -> i64 {
        let drift = if self.use_drift { self.drift } else { 0.0 };
        ours + (self.offset + drift * (ours - self.last_update) as f64).round() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measurement_takes_the_middle_of_the_round_trip() {
        // The server is 1000 ahead; 10 there, 30 back, 5 in between.
        let m = Measurement::new(100, 1110, 1115, 145);
        assert_eq!(m, Measurement { offset: 990, max_error: 20, at: 145 });
    }

    #[test]
    fn it_follows_an_offset_and_a_drift() {
        let mut filter = TimeFilter::default();
        assert!(!filter.is_synchronized());
        // The server's clock runs 50 ppm fast and is 5 s ahead at zero.
        let server = |t: i64| t + 5_000_000 + t / 20_000;
        for n in 1..=200 {
            let at = n * 8_000_000;
            let jitter = if n % 2 == 0 { 100 } else { -100 };
            filter.update(Measurement { offset: server(at) - at + jitter, max_error: 500, at });
            assert!(filter.is_synchronized());
        }
        let later = 200 * 8_000_000 + 4_000_000;
        let error = filter.server_time(later) - server(later);
        assert!(error.abs() < 150, "{error} µs off");
    }

    #[test]
    fn useless_measurements_are_ignored() {
        let mut filter = TimeFilter::default();
        filter.update(Measurement { offset: 7, max_error: 0, at: 10 });
        assert!(!filter.is_synchronized());
        filter.update(Measurement { offset: 7, max_error: 1, at: 10 });
        filter.update(Measurement { offset: 900, max_error: 1, at: 10 });
        assert_eq!(filter.server_time(20), 27);
    }
}
