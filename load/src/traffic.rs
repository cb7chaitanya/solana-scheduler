//! Decides who pays whom. The same settings always give the same traffic, so two schedulers can
//! be compared on equal terms.

use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Shape {
    /// Transfers that share no accounts, so all could run in parallel.
    Unrelated,
    /// Everyone pays one account, so none can run in parallel.
    Hot,
    /// 3 in 10 pay one of a few popular accounts, and 1 in 20 bids a much higher fee. These
    /// shares are made up, not measured on mainnet.
    Mix,
}

const POPULAR_ACCOUNTS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payment {
    pub payer: usize,
    pub receiver: usize,
    /// Priority fee bid, in micro-lamports per compute unit.
    pub price: u64,
}

pub struct Traffic {
    shape: Shape,
    accounts: usize,
    max_price: u64,
    random: Random,
    next: usize,
}

impl Traffic {
    /// `accounts` is the number of payers, and also of receivers.
    pub fn new(shape: Shape, accounts: usize, max_price: u64, seed: u64) -> Self {
        assert!(accounts > POPULAR_ACCOUNTS as usize);
        Self {
            shape,
            accounts,
            max_price,
            random: Random(seed),
            next: 0,
        }
    }
}

impl Iterator for Traffic {
    type Item = Payment;

    fn next(&mut self) -> Option<Payment> {
        let payer = self.next % self.accounts;
        self.next += 1;
        // Always draw the same number of random values, whatever is done with them.
        let [price, bidder, popular, which] = std::array::from_fn(|_| self.random.next());
        let mut price = price % (self.max_price + 1);
        let receiver = match self.shape {
            Shape::Unrelated => payer,
            Shape::Hot => 0,
            Shape::Mix => {
                if bidder % 20 == 0 {
                    price = price.saturating_mul(20);
                }
                if popular % 10 < 3 {
                    (which % POPULAR_ACCOUNTS) as usize
                } else {
                    payer
                }
            }
        };
        Some(Payment {
            payer,
            receiver,
            price,
        })
    }
}

/// SplitMix64: tiny, well known, and the same on every machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

#[cfg(test)]
mod tests {
    use {super::*, std::collections::HashSet};

    fn take(shape: Shape, seed: u64) -> Vec<Payment> {
        Traffic::new(shape, 100, 1000, seed).take(10_000).collect()
    }

    #[test]
    fn the_same_seed_gives_the_same_traffic() {
        for shape in [Shape::Unrelated, Shape::Hot, Shape::Mix] {
            assert_eq!(take(shape, 1), take(shape, 1));
            assert_ne!(take(shape, 1), take(shape, 2));
        }
    }

    #[test]
    fn unrelated_payments_share_nothing_until_payers_repeat() {
        let payments = take(Shape::Unrelated, 1);
        let receivers: HashSet<_> = payments[..100].iter().map(|p| p.receiver).collect();
        let payers: HashSet<_> = payments[..100].iter().map(|p| p.payer).collect();
        assert_eq!((receivers.len(), payers.len()), (100, 100));
    }

    #[test]
    fn hot_payments_all_go_to_one_account() {
        assert!(take(Shape::Hot, 1).iter().all(|p| p.receiver == 0));
    }

    #[test]
    fn mixed_payments_have_about_the_stated_shares() {
        let payments = take(Shape::Mix, 1);
        let popular = payments.iter().filter(|p| p.receiver != p.payer).count();
        // A few popular payments are to the payer's own receiver, so slightly under 3000.
        assert!((2800..3200).contains(&popular), "{popular}");
        let high = payments.iter().filter(|p| p.price > 1000).count();
        assert!((350..650).contains(&high), "{high}");
    }
}
