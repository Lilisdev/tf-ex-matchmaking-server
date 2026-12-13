//! Glicko-2 (Mark Glickman, "Example of the Glicko-2 system", 2013), one rating period per
//! match.

use serde::{Deserialize, Serialize};

pub const GLICKO_SCALE: f64 = 173.7178;
/// Hyperfold (user 13/12: "new players start at 1000"): the scale of the bots, where the best
/// Quick Play bot (and the bots' league anchor AINova) is 1000.
pub const START_RATING: f64 = 1000.0;
pub const START_RD: f64 = 350.0;
pub const START_VOLATILITY: f64 = 0.06;
pub const TAU: f64 = 0.5;
const CONVERGENCE: f64 = 0.000_001;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Glicko {
    pub rating: f64,
    pub rd: f64,
    pub volatility: f64,
}

impl Default for Glicko {
    fn default() -> Self {
        Self {
            rating: START_RATING,
            rd: START_RD,
            volatility: START_VOLATILITY,
        }
    }
}

/// One game against an opponent: `score` is 1 (win), 0.5 (draw) or 0 (loss).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GameResult {
    pub opponent_rating: f64,
    pub opponent_rd: f64,
    pub score: f64,
}

fn g(phi: f64) -> f64 {
    1.0 / (1.0 + 3.0 * phi * phi / (std::f64::consts::PI * std::f64::consts::PI)).sqrt()
}

impl Glicko {
    /// The rating after one rating period with these games (unchanged without games).
    pub fn updated(&self, games: &[GameResult]) -> Glicko {
        if games.is_empty() {
            return *self;
        }

        let mu = (self.rating - START_RATING) / GLICKO_SCALE;
        let phi = self.rd / GLICKO_SCALE;
        let sigma = self.volatility;

        let mut inverse_v = 0.0;
        let mut improvement = 0.0;

        for game in games {
            let mu_j = (game.opponent_rating - START_RATING) / GLICKO_SCALE;
            let g_j = g(game.opponent_rd / GLICKO_SCALE);
            let expected = 1.0 / (1.0 + (-g_j * (mu - mu_j)).exp());

            inverse_v += g_j * g_j * expected * (1.0 - expected);
            improvement += g_j * (game.score - expected);
        }

        let v = 1.0 / inverse_v;
        let delta = v * improvement;

        let a = (sigma * sigma).ln();
        let f = |x: f64| {
            let ex = x.exp();
            let d = phi * phi + v + ex;
            ex * (delta * delta - phi * phi - v - ex) / (2.0 * d * d) - (x - a) / (TAU * TAU)
        };

        let mut big_a = a;
        let mut big_b = if delta * delta > phi * phi + v {
            (delta * delta - phi * phi - v).ln()
        } else {
            let mut k = 1.0;
            while f(a - k * TAU) < 0.0 {
                k += 1.0;
            }
            a - k * TAU
        };

        let mut f_a = f(big_a);
        let mut f_b = f(big_b);

        while (big_b - big_a).abs() > CONVERGENCE {
            let big_c = big_a + (big_a - big_b) * f_a / (f_b - f_a);
            let f_c = f(big_c);

            if f_c * f_b <= 0.0 {
                big_a = big_b;
                f_a = f_b;
            } else {
                f_a /= 2.0;
            }

            big_b = big_c;
            f_b = f_c;
        }

        let new_sigma = (big_a / 2.0).exp();
        let phi_star = (phi * phi + new_sigma * new_sigma).sqrt();
        let new_phi = 1.0 / (1.0 / (phi_star * phi_star) + 1.0 / v).sqrt();
        let new_mu = mu + new_phi * new_phi * improvement;

        Glicko {
            rating: new_mu * GLICKO_SCALE + START_RATING,
            rd: new_phi * GLICKO_SCALE,
            volatility: new_sigma,
        }
    }

    /// Moves `weight` of the way from `self` to `updated` on each of rating, RD and volatility
    /// (weight 0.5 = half of the Glicko-2 delta, used for games against bots).
    pub fn weighted_towards(&self, updated: &Glicko, weight: f64) -> Glicko {
        Glicko {
            rating: self.rating + weight * (updated.rating - self.rating),
            rd: self.rd + weight * (updated.rd - self.rd),
            volatility: self.volatility + weight * (updated.volatility - self.volatility),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glickman_paper_example() {
        let player = Glicko {
            rating: START_RATING,
            rd: 200.0,
            volatility: 0.06,
        };

        let updated = player.updated(&[
            GameResult {
                opponent_rating: START_RATING - 100.0,
                opponent_rd: 30.0,
                score: 1.0,
            },
            GameResult {
                opponent_rating: START_RATING + 50.0,
                opponent_rd: 100.0,
                score: 0.0,
            },
            GameResult {
                opponent_rating: START_RATING + 200.0,
                opponent_rd: 300.0,
                score: 0.0,
            },
        ]);

        assert!((updated.rating - (START_RATING - 35.94)).abs() < 0.01, "{:?}", updated);
        assert!((updated.rd - 151.52).abs() < 0.01, "{:?}", updated);
        assert!((updated.volatility - 0.05999).abs() < 0.00001, "{:?}", updated);
    }

    #[test]
    fn no_games_no_change_and_half_weight_halves() {
        let player = Glicko::default();
        assert_eq!(player.updated(&[]), player);

        let full = player.updated(&[GameResult {
            opponent_rating: START_RATING,
            opponent_rd: 100.0,
            score: 1.0,
        }]);
        let half = player.weighted_towards(&full, 0.5);

        assert!((half.rating - (START_RATING + (full.rating - START_RATING) / 2.0)).abs() < 1e-9);
        assert!((half.rd - (350.0 + (full.rd - 350.0) / 2.0)).abs() < 1e-9);
    }
}
