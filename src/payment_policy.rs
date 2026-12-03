//! Local x402 signing policy and persistent reservation budget.

use alloy::primitives::{Address, U256};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    wallet: Address,
    chain_id: u64,
    token: Address,
    recipients: Vec<Address>,
    max_per_payment: String,
    budget: String,
}

pub(crate) fn reserve(
    wallet: Address,
    chain_id: u64,
    token: Address,
    recipient: Address,
    amount: U256,
) -> Result<()> {
    let dir = crate::utils::home_dir()?.join(".x402wallet");
    reserve_in(&dir, wallet, chain_id, token, recipient, amount)
}

fn reserve_in(
    dir: &Path,
    wallet: Address,
    chain_id: u64,
    token: Address,
    recipient: Address,
    amount: U256,
) -> Result<()> {
    let path = dir.join("payment-policy.json");
    let policy = fs::read(&path)
        .with_context(|| format!("cannot read local payment policy at {}", path.display()))?;
    let rules: Vec<Rule> =
        serde_json::from_slice(&policy).context("invalid local payment policy")?;
    let mut matched = rules
        .iter()
        .filter(|rule| (rule.wallet, rule.chain_id, rule.token) == (wallet, chain_id, token));
    let rule = matched
        .next()
        .context("wallet, chain and token are not approved")?;
    if matched.next().is_some() {
        bail!("duplicate local payment policy rules for wallet, chain and token");
    }
    if !rule.recipients.contains(&recipient) {
        bail!("payment recipient is not approved by the local policy");
    }
    let max = U256::from_str_radix(&rule.max_per_payment, 10).context("invalid payment limit")?;
    let budget = U256::from_str_radix(&rule.budget, 10).context("invalid payment budget")?;
    if amount.is_zero() || amount > max || max > budget {
        bail!("payment amount or configured limit is outside the local policy");
    }

    // One ledger per wallet/chain/token: switching recipients or changing a
    // limit cannot give us another budget. Lock through read/check/append.
    let ledger = dir.join(format!(
        "payment-budget-{wallet:#x}-{chain_id}-{token:#x}.log"
    ));
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(ledger)
        .context("cannot open payment budget ledger")?;
    file.lock().context("cannot lock payment budget ledger")?;
    let total = read_total(&mut file)?;
    if total
        .checked_add(amount)
        .context("payment budget overflow")?
        > budget
    {
        bail!("local payment budget exhausted");
    }
    file.write_all(format!("{amount}\n").as_bytes())?;
    file.sync_all()
        .context("cannot persist payment reservation")?;
    // Persist the directory entry too when the ledger was newly created.
    #[cfg(unix)]
    File::open(dir)?
        .sync_all()
        .context("cannot persist ledger directory")?;
    Ok(())
}

fn read_total(file: &mut File) -> Result<U256> {
    let mut entries = String::new();
    file.read_to_string(&mut entries)?;
    if !entries.is_empty() && !entries.ends_with('\n') {
        bail!("incomplete payment budget ledger; signing refused");
    }
    entries.lines().try_fold(U256::ZERO, |total, line| {
        let amount = U256::from_str_radix(line, 10).context("invalid payment budget ledger")?;
        total
            .checked_add(amount)
            .context("payment budget ledger overflow")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WALLET: Address = Address::new([1; 20]);
    const TOKEN: Address = Address::new([2; 20]);
    const RECIPIENT: Address = Address::new([3; 20]);
    const OTHER: Address = Address::new([4; 20]);
    const CHAIN: u64 = 84532;

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("x402-policy-{}", rand::random::<u128>()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write_policy(&self) {
            let rules = serde_json::json!([{
                "wallet": WALLET,
                "chain_id": CHAIN,
                "token": TOKEN,
                "recipients": [RECIPIENT, OTHER],
                "max_per_payment": "6",
                "budget": "10"
            }]);
            fs::write(self.0.join("payment-policy.json"), rules.to_string()).unwrap();
        }

        fn reserve(&self, recipient: Address, amount: u64) -> Result<()> {
            reserve_in(&self.0, WALLET, CHAIN, TOKEN, recipient, U256::from(amount))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn requires_a_local_policy_and_checks_scope_before_creating_a_ledger() {
        let dir = TestDir::new();
        assert!(dir.reserve(RECIPIENT, 1).is_err());
        dir.write_policy();
        assert!(dir.reserve(Address::ZERO, 1).is_err());
        assert!(dir.reserve(RECIPIENT, 7).is_err());
        assert!(dir.reserve(RECIPIENT, 0).is_err());
        for (wallet, chain, token) in [
            (OTHER, CHAIN, TOKEN),
            (WALLET, 1, TOKEN),
            (WALLET, CHAIN, OTHER),
        ] {
            assert!(reserve_in(&dir.0, wallet, chain, token, RECIPIENT, U256::from(1)).is_err());
        }
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn budget_persists_and_is_shared_across_approved_recipients() {
        let dir = TestDir::new();
        dir.write_policy();
        dir.reserve(RECIPIENT, 6).unwrap();
        assert!(dir.reserve(OTHER, 5).is_err());
        dir.reserve(OTHER, 4).unwrap();
        assert!(dir.reserve(RECIPIENT, 1).is_err());
    }

    #[test]
    fn incomplete_ledger_denies_future_reservations() {
        let dir = TestDir::new();
        dir.write_policy();
        let ledger = dir
            .0
            .join(format!("payment-budget-{WALLET:#x}-{CHAIN}-{TOKEN:#x}.log"));
        fs::write(ledger, "1").unwrap();
        assert!(dir.reserve(RECIPIENT, 1).is_err());
    }

    #[test]
    fn duplicate_rules_are_rejected() {
        let dir = TestDir::new();
        dir.write_policy();
        let path = dir.0.join("payment-policy.json");
        let mut rules: Vec<serde_json::Value> =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        rules.push(rules[0].clone());
        fs::write(path, serde_json::to_vec(&rules).unwrap()).unwrap();
        assert!(dir.reserve(RECIPIENT, 1).is_err());
    }

    #[test]
    fn concurrent_reservations_cannot_overspend() {
        let dir = TestDir::new();
        dir.write_policy();
        std::thread::scope(|scope| {
            let a = scope.spawn(|| dir.reserve(RECIPIENT, 6).is_ok());
            let b = scope.spawn(|| dir.reserve(OTHER, 6).is_ok());
            assert_ne!(a.join().unwrap(), b.join().unwrap());
        });
    }
}
