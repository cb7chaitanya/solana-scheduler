//! The few validator RPC calls we need.

use {
    anyhow::{Context, Result, bail},
    serde_json::{Value, json},
    solana_hash::Hash,
    std::{net::SocketAddr, time::Duration},
};

/// Full blocks of small transactions can be large.
const MAX_RESPONSE: u64 = 512 * 1024 * 1024;

#[derive(Clone)]
pub struct Rpc {
    url: String,
    agent: ureq::Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockTransaction {
    pub signature: String,
    pub fee: u64,
    pub cost: u64,
    pub failed: bool,
}

impl Rpc {
    pub fn new(url: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        Self { url, agent }
    }

    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut response: Value = self
            .agent
            .post(&self.url)
            .send_json(&request)
            .with_context(|| format!("{method} failed at {}", self.url))?
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_json()?;
        if let Some(error) = response.get("error") {
            bail!("{method}: {error}");
        }
        Ok(response["result"].take())
    }

    pub fn version(&self) -> Result<String> {
        let version = self.call("getVersion", json!([]))?;
        Ok(version["solana-core"].as_str().unwrap_or("?").to_string())
    }

    pub fn slot(&self, commitment: &str) -> Result<u64> {
        self.call("getSlot", json!([{"commitment": commitment}]))?
            .as_u64()
            .context("bad slot")
    }

    pub fn latest_blockhash(&self) -> Result<Hash> {
        let result = self.call("getLatestBlockhash", json!([{"commitment": "processed"}]))?;
        Ok(result["value"]["blockhash"]
            .as_str()
            .context("no blockhash")?
            .parse()?)
    }

    pub fn balance(&self, address: &str) -> Result<u64> {
        let params = json!([address, {"commitment": "confirmed"}]);
        self.call("getBalance", params)?["value"]
            .as_u64()
            .context("bad balance")
    }

    /// Where the only validator of a test cluster takes transactions.
    pub fn tpu_address(&self) -> Result<SocketAddr> {
        let nodes = self.call("getClusterNodes", json!([]))?;
        let [node] = nodes.as_array().context("no nodes")?.as_slice() else {
            bail!("expected exactly one validator. This tool is only for test validators");
        };
        Ok(node["tpuQuic"]
            .as_str()
            .context("no QUIC address")?
            .parse()?)
    }

    pub fn blocks(&self, first: u64, last: u64) -> Result<Vec<u64>> {
        if first > last {
            return Ok(Vec::new());
        }
        let params = json!([first, last, {"commitment": "confirmed"}]);
        let slots = self.call("getBlocks", params)?;
        let slots = slots.as_array().context("bad block list")?;
        Ok(slots.iter().filter_map(Value::as_u64).collect())
    }

    /// Everything in a block except votes.
    pub fn block(&self, slot: u64) -> Result<Vec<BlockTransaction>> {
        let block = self.call(
            "getBlock",
            json!([slot, {
                "commitment": "confirmed",
                "encoding": "json",
                "transactionDetails": "full",
                "maxSupportedTransactionVersion": 0,
                "rewards": false,
            }]),
        )?;
        let transactions = block["transactions"].as_array().context("bad block")?;
        transactions
            .iter()
            .filter(|entry| !is_vote(entry))
            .map(|entry| parse(entry).with_context(|| format!("unexpected block data: {entry}")))
            .collect()
    }
}

fn is_vote(entry: &Value) -> bool {
    const VOTE_PROGRAM: &str = "Vote111111111111111111111111111111111111111";
    entry["transaction"]["message"]["accountKeys"]
        .as_array()
        .is_some_and(|keys| keys.iter().any(|key| key == VOTE_PROGRAM))
}

fn parse(entry: &Value) -> Option<BlockTransaction> {
    let meta = &entry["meta"];
    Some(BlockTransaction {
        signature: entry["transaction"]["signatures"][0].as_str()?.to_string(),
        fee: meta["fee"].as_u64()?,
        cost: meta["costUnits"].as_u64()?,
        failed: !meta["err"].is_null(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, err: Value) -> Value {
        json!({
            "transaction": {"signatures": ["abc"], "message": {"accountKeys": [key]}},
            "meta": {"fee": 5000, "costUnits": 1234, "err": err},
        })
    }

    #[test]
    fn reads_transactions() {
        let good = parse(&entry("someone", Value::Null)).unwrap();
        assert_eq!((good.fee, good.cost, good.failed), (5000, 1234, false));
        let failed = entry("someone", json!("AccountNotFound"));
        assert!(parse(&failed).unwrap().failed);
    }

    #[test]
    fn missing_cost_is_an_error_not_zero() {
        let mut entry = entry("someone", Value::Null);
        entry["meta"]["costUnits"] = Value::Null;
        assert_eq!(parse(&entry), None);
    }

    #[test]
    fn recognises_votes() {
        let vote = "Vote111111111111111111111111111111111111111";
        assert!(is_vote(&entry(vote, Value::Null)));
        assert!(!is_vote(&entry("someone", Value::Null)));
    }
}
