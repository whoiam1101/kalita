/*!
 * Rent-or-buy context unloading planner: decides when and from which index
 * replacing old command outputs with file links saves more than cache rewrite cost.
 */

/// Dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input: f64,
    pub cached: f64,
    pub cache_write: f64,
    pub output: f64,
}

/// One context item. `link`: its size once unloaded; None if it must stay as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub tokens: u64,
    pub link: Option<u64>,
    /// Requests that already carried it.
    pub sent: u64,
}

/// Unload every piece with a link starting at `from`. Money in dollars.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub from: usize,
    pub freed: u64,
    pub paid: f64,
    pub price: f64,
}

/// Tokens of the extra request if the model needs an unloaded output again.
const ASK_AGAIN: f64 = 200.0;

/// One pass from the end; every possible place is considered exactly.
/// `cold`: the provider's cache has expired, so the whole context will be stored again anyway.
#[must_use]
pub fn plan(pieces: &[Piece], p: &Price, cold: bool) -> Option<Plan> {
    let total: u64 = pieces.iter().map(|x| x.tokens).sum();
    let delta = (p.cache_write - p.cached).max(0.0);
    let (mut freed, mut rest, mut count, mut kept) = (0u64, 0u64, 0u64, 0.0);
    let (mut best, mut best_gain) = (None, 0.0);
    for (from, x) in pieces.iter().enumerate().rev() {
        let Some(link) = x.link.filter(|l| *l < x.tokens) else {
            rest += x.tokens;
            continue;
        };
        let gone = x.tokens - link;
        freed += gone;
        rest += link;
        count += 1;
        kept += gone as f64 * x.sent as f64 * p.cached;
        let rewrite = if cold { 0.0 } else { rest as f64 * delta };
        let again = total as f64 * p.cached
            + ASK_AGAIN * p.output
            + freed as f64 / count as f64 * p.cache_write;
        let paid = if cold {
            kept.max(freed as f64 * p.cached) + freed as f64 * delta
        } else {
            kept
        };
        let gain = paid - rewrite - again;
        if gain > best_gain {
            best_gain = gain;
            best = Some(Plan {
                from,
                freed,
                paid: paid / 1e6,
                price: (rewrite + again) / 1e6,
            });
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    const OPUS: Price = Price {
        input: 4.0,
        cached: 0.2,
        cache_write: 5.0,
        output: 20.0,
    };
    const ASTRA: Price = Price {
        input: 10.0,
        cached: 1.0,
        cache_write: 12.5,
        output: 50.0,
    };
    struct Rng(u64);
    impl Rng {
        fn n(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        fn f(&mut self) -> f64 {
            (self.n(1 << 30) as f64 + 0.5) / (1u64 << 30) as f64
        }
        fn log(&mut self, m: f64, s: f64) -> f64 {
            (m + s * (-2.0 * self.f().ln()).sqrt() * (std::f64::consts::TAU * self.f()).cos()).exp()
        }
    }

    /// The same definition written the slow and obvious way.
    fn slow(x: &[Piece], p: &Price, cold: bool) -> Option<usize> {
        let total: f64 = x.iter().map(|i| i.tokens as f64).sum();
        let delta = (p.cache_write - p.cached).max(0.0);
        (0..x.len())
            .rev()
            .filter(|k| x[*k].link.is_some_and(|l| l < x[*k].tokens))
            .map(|k| {
                let go: Vec<&Piece> = x[k..]
                    .iter()
                    .filter(|i| i.link.is_some_and(|l| l < i.tokens))
                    .collect();
                let size = |i: &Piece| (i.tokens - i.link.unwrap()) as f64;
                let freed: f64 = go.iter().map(|i| size(i)).sum();
                let kept: f64 = go.iter().map(|i| size(i) * i.sent as f64 * p.cached).sum();
                let rest = x[k..].iter().map(|i| i.tokens as f64).sum::<f64>() - freed;
                let again =
                    total * p.cached + 200.0 * p.output + freed / go.len() as f64 * p.cache_write;
                let gain = if cold {
                    kept.max(freed * p.cached) + freed * delta
                } else {
                    kept - rest * delta
                } - again;
                (k, gain)
            })
            .fold(
                (None, 1e-6),
                |b, (k, g)| if g > b.1 + 1e-6 { (Some(k), g) } else { b },
            )
            .0
    }
    #[test]
    fn fast_pass_equals_full_search() {
        let mut g = Rng(7);
        let (mut some, mut none) = (0, 0);
        for _ in 0..10_000 {
            let x: Vec<Piece> = (0..g.n(25))
                .map(|_| {
                    let t = g.n(12_000) + 1;
                    Piece {
                        tokens: t,
                        link: (g.n(2) == 0).then_some(25),
                        sent: g.n(90),
                    }
                })
                .collect();
            let (p, cold) = (if g.n(2) == 0 { OPUS } else { ASTRA }, g.n(4) == 0);
            let a = plan(&x, &p, cold).map(|v| v.from);
            assert_eq!(a, slow(&x, &p, cold), "{x:?}");
            if a.is_some() { some += 1 } else { none += 1 }
        }
        assert!(some > 1000 && none > 1000, "{some} {none}");
    }
    fn out(tokens: u64, sent: u64) -> Piece {
        Piece {
            tokens,
            link: Some(25),
            sent,
        }
    }
    fn text(tokens: u64) -> Piece {
        Piece {
            tokens,
            link: None,
            sent: 0,
        }
    }
    #[test]
    fn waits_until_it_pays_off() {
        let at = |sent| plan(&[text(5000), out(50_000, sent), text(10_000)], &OPUS, false);
        assert_eq!(at(3), None);
        let first = (0..200).find(|s| at(*s).is_some()).unwrap();
        assert!((5..40).contains(&first), "{first}");
        // A small output deep in a long context is never worth it in a session of normal length.
        assert_eq!(plan(&[out(5000, 300), text(100_000)], &OPUS, false), None);
    }
    #[test]
    fn expired_cache_makes_it_cheap() {
        let x = [text(5000), out(50_000, 1), out(50_000, 1), text(60_000)];
        assert_eq!(plan(&x, &OPUS, false), None);
        assert_eq!(plan(&x, &OPUS, true).map(|p| p.from), Some(1));
        // One output may well be needed again, so alone it stays; a trifle stays too.
        assert_eq!(plan(&[text(5000), out(50_000, 1)], &OPUS, true), None);
        assert_eq!(
            plan(&[text(9), out(300, 1), out(300, 1)], &OPUS, true),
            None
        );
    }
    #[test]
    fn free_or_local_model_is_left_alone() {
        assert_eq!(
            plan(
                &[out(90_000, 99)],
                &Price {
                    input: 0.0,
                    cached: 0.0,
                    cache_write: 0.0,
                    output: 0.0
                },
                true
            ),
            None
        );
        assert_eq!(plan(&[], &OPUS, true), None);
    }
    #[test]
    fn inverted_cache_price_is_clamped_consistently() {
        let inverted = Price {
            input: 2.0,
            cached: 5.0,
            cache_write: 1.0,
            output: 10.0,
        };
        let x = [text(5000), out(50_000, 10), text(10_000)];
        assert_eq!(
            plan(&x, &inverted, true).map(|p| p.from),
            slow(&x, &inverted, true)
        );
        assert_eq!(
            plan(&x, &inverted, false).map(|p| p.from),
            slow(&x, &inverted, false)
        );
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Rule {
        Late,
        OldestFirst,
        Plan,
    }
    /// Synthetic sessions; the window is 200K, an unloaded output is needed again with chance `q`.
    fn session(seed: u64, p: &Price, rule: Rule, pause: f64, q: f64) -> f64 {
        let mut g = Rng(seed * 7919 + 1);
        for _ in 0..5 {
            g.n(2);
        }
        let turns = g.log(3.3, 0.9).clamp(3.0, 400.0) as u64;
        let mut x = vec![(text(5000), 0u64)]; // piece, turn it appeared
        let (mut cost, mut cached, mut gone) = (0.0, 0.0f64, vec![]);
        for t in 0..turns {
            let (o, m, cold, u) = (
                g.log(6.3, 1.3).min(10_000.0) as u64,
                g.log(5.8, 0.6) as u64,
                g.f() < pause,
                g.f(),
            );
            if cold {
                cached = 0.0;
            }
            let total = |x: &[(Piece, u64)]| x.iter().map(|i| i.0.tokens as f64).sum::<f64>();
            let outs: Vec<usize> = (0..x.len()).filter(|i| x[*i].0.link.is_some()).collect();
            let safe = if outs.len() > 3 {
                outs[outs.len() - 3]
            } else {
                0
            };
            let view: Vec<Piece> = x
                .iter()
                .enumerate()
                .map(|(i, (v, born))| Piece {
                    link: v.link.filter(|_| i < safe),
                    sent: t - born,
                    ..*v
                })
                .collect();
            let mut need = f64::MAX;
            let mut from = match rule {
                Rule::Plan => plan(&view, p, cold).map(|v| v.from),
                Rule::OldestFirst if total(&x) > 180_000.0 => {
                    need = total(&x) - 180_000.0;
                    Some(0)
                }
                _ => None,
            };
            if from.is_none() && total(&x) > 190_000.0 {
                from = Some(0);
            }
            if let Some(k) = from {
                let before = x.clone();
                for (piece, _) in &mut x[k..safe] {
                    if need > 0.0 && piece.link.is_some() && piece.tokens > 50 {
                        gone.push(piece.tokens);
                        need -= piece.tokens as f64;
                        *piece = Piece {
                            tokens: 25,
                            link: None,
                            sent: 0,
                        };
                    }
                }
                let kept = x.iter().zip(&before).take_while(|(a, b)| a == b).count();
                cached = cached.min(total(&x[..kept]));
            }
            let sum = total(&x);
            cost += cached * p.cached + (sum - cached) * p.cache_write + m as f64 * p.output;
            cached = sum;
            let mut extra = 0;
            if u < q && !gone.is_empty() {
                extra = gone.swap_remove((u / q * gone.len() as f64) as usize);
                cost += sum * p.cached + 200.0 * p.output;
            }
            x.push((text(m), t));
            x.push((
                Piece {
                    tokens: o + extra,
                    link: Some(25),
                    sent: 0,
                },
                t + 1,
            ));
        }
        cost / 1e6
    }
    #[test]
    fn cheaper_than_simple_rules_on_synthetic_sessions() {
        for (name, p) in [("opus5.5", OPUS), ("astra", ASTRA)] {
            for (pause, q) in [(0.0, 0.05), (0.01, 0.05), (0.03, 0.05), (0.03, 0.2)] {
                let sum = |r| (1..=600).map(|s| session(s, &p, r, pause, q)).sum::<f64>();
                let (late, old, plan) = (sum(Rule::Late), sum(Rule::OldestFirst), sum(Rule::Plan));
                println!(
                    "{name} pause {pause} again {q}: plan {:.0}%, oldest first {:.0}%",
                    100.0 * plan / late,
                    100.0 * old / late
                );
                assert!(plan < late * 0.97 && plan < old);
            }
        }
    }
}
