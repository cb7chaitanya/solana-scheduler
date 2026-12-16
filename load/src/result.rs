//! Turns blocks into the numbers we compare.

use {
    crate::rpc::BlockTransaction,
    serde_json::{Value, json},
    std::{collections::HashMap, fmt, ops::Range},
};

/// Our transactions in each block, by slot.
pub type Blocks = Vec<(u64, Vec<BlockTransaction>)>;

#[derive(Debug, PartialEq)]
pub struct RunResult {
    sent: usize,
    /// Landed by the time we stopped looking.
    landed: usize,
    failed: usize,
    /// Everything below only counts blocks made while we were sending. Later blocks would also
    /// hold the transactions that a scheduler put off, which hides its choices.
    blocks: u64,
    transactions: u64,
    cost: u64,
    earned: u64,
    wait_typical: u64,
    wait_slowest: u64,
}

impl RunResult {
    /// `sent` gives the slot each signature was sent in, and `base_fee` is the part of each fee
    /// that is not a tip. Returns `None` if nothing landed while sending.
    pub fn new(
        sent: &HashMap<String, u64>,
        blocks: &Blocks,
        while_sending: Range<u64>,
        base_fee: u64,
    ) -> Option<Self> {
        let everything = || blocks.iter().flat_map(|(_, transactions)| transactions);
        // The first blocks can be empty while traffic is on its way.
        let counted: Vec<_> = blocks
            .iter()
            .filter(|(slot, _)| while_sending.contains(slot))
            .skip_while(|(_, transactions)| transactions.is_empty())
            .collect();
        let mut waits = Vec::new();
        let (mut cost, mut earned) = (0, 0);
        for (slot, transactions) in &counted {
            for transaction in transactions {
                waits.push(slot.saturating_sub(sent[&transaction.signature]));
                cost += transaction.cost;
                // Half of the base fee is burned. The validator keeps the rest.
                earned += transaction.fee - base_fee / 2;
            }
        }
        waits.sort_unstable();
        let last = waits.len().checked_sub(1)?;
        Some(Self {
            sent: sent.len(),
            landed: everything().count(),
            failed: everything()
                .filter(|transaction| transaction.failed)
                .count(),
            blocks: counted.len() as u64,
            transactions: waits.len() as u64,
            cost,
            earned,
            wait_typical: waits[last / 2],
            wait_slowest: waits[last * 95 / 100],
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "sent": self.sent,
            "landed": self.landed,
            "failed": self.failed,
            "blocks": self.blocks,
            "transactions_per_block": self.transactions / self.blocks,
            "cost_per_block": self.cost / self.blocks,
            "earned_per_block": self.earned / self.blocks,
            "wait_typical": self.wait_typical,
            "wait_slowest": self.wait_slowest,
        })
    }
}

impl fmt::Display for RunResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "landed        {} of {}", self.landed, self.sent)?;
        writeln!(f, "failed        {}", self.failed)?;
        writeln!(f, "while sending ({} blocks)", self.blocks)?;
        writeln!(
            f,
            "  per block   {} transactions",
            self.transactions / self.blocks
        )?;
        writeln!(f, "              {} cost units", self.cost / self.blocks)?;
        writeln!(
            f,
            "              {} lamports earned",
            self.earned / self.blocks
        )?;
        writeln!(
            f,
            "  slots waited {} typical, {} for the slowest 5%",
            self.wait_typical, self.wait_slowest
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn landed(signature: &str, fee: u64) -> BlockTransaction {
        BlockTransaction {
            signature: signature.to_string(),
            fee,
            cost: 100,
            failed: false,
        }
    }

    #[test]
    fn counts_only_blocks_made_while_sending() {
        let sent = ["a", "b", "c", "d"]
            .map(|name| (name.to_string(), 10))
            .into();
        let blocks = vec![
            (10, vec![]),
            (11, vec![landed("a", 5100), landed("b", 5000)]),
            (12, vec![]),
            (13, vec![landed("c", 5000)]),
            (14, vec![landed("d", 99_000)]),
        ];
        let result = RunResult::new(&sent, &blocks, 10..14, 5000).unwrap();
        assert_eq!((result.landed, result.transactions), (4, 3));
        // Slot 12 counts, because a scheduler that leaves a block empty should pay for it.
        assert_eq!(result.blocks, 3);
        assert_eq!((result.cost, result.earned), (300, 2600 + 2500 + 2500));
        assert_eq!((result.wait_typical, result.wait_slowest), (1, 1));
    }

    #[test]
    fn nothing_landed_is_not_a_result() {
        let sent = HashMap::from([("a".to_string(), 10)]);
        assert_eq!(
            RunResult::new(&sent, &vec![(10, vec![])], 10..12, 5000),
            None
        );
    }
}
