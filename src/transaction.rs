//! Reads what the scheduler needs from a raw transaction.

use {
    crate::locks::{AccountUse, Address},
    agave_transaction_view::transaction_view::SanitizedTransactionView,
};

/// The accounts a transaction uses, or `None` if it is malformed.
///
/// `looked_up` holds the accounts it names through address lookup tables, writable ones first,
/// as the check worker returns them.
///
/// Agave turns some writable accounts into read-only ones, such as programs. We do not, so we
/// may lock a little too much but never too little.
pub fn accounts(bytes: &[u8], looked_up: &[Address]) -> Option<Vec<AccountUse>> {
    let view = SanitizedTransactionView::try_new_sanitized(bytes).ok()?;
    let keys = view.static_account_keys();
    let signed = usize::from(view.num_required_signatures());
    let writable_signed = signed - usize::from(view.num_readonly_signed_static_accounts());
    let writable_unsigned = keys.len() - usize::from(view.num_readonly_unsigned_static_accounts());

    let writable_looked_up = usize::from(view.total_writable_lookup_accounts());
    let all_looked_up = writable_looked_up + usize::from(view.total_readonly_lookup_accounts());
    if looked_up.len() != all_looked_up {
        return None;
    }

    let named = keys.iter().enumerate().map(|(index, key)| AccountUse {
        address: key.to_bytes(),
        writable: index < writable_signed || (signed..writable_unsigned).contains(&index),
    });
    let looked_up = looked_up
        .iter()
        .enumerate()
        .map(|(index, address)| AccountUse {
            address: *address,
            writable: index < writable_looked_up,
        });
    Some(named.chain(looked_up).collect())
}

pub fn first_signature(bytes: &[u8]) -> Option<String> {
    let view = SanitizedTransactionView::try_new_sanitized(bytes).ok()?;
    Some(view.signatures().first()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two signers (second read-only), then one writable and one read-only account.
    fn message_body() -> Vec<u8> {
        let mut bytes = vec![2, 1, 1, 4];
        for key in 1..=4 {
            bytes.extend([key; 32]);
        }
        bytes.extend([9; 32]);
        // One instruction: program 3, accounts 0 and 2, no data.
        bytes.extend([1, 3, 2, 0, 2, 0]);
        bytes
    }

    fn signed(message: &[u8]) -> Vec<u8> {
        let mut bytes = vec![2];
        bytes.extend([7; 128]);
        bytes.extend(message);
        bytes
    }

    fn use_of(key: u8, writable: bool) -> AccountUse {
        AccountUse {
            address: [key; 32],
            writable,
        }
    }

    const NAMED: [(u8, bool); 4] = [(1, true), (2, false), (3, true), (4, false)];

    #[test]
    fn reads_accounts_of_a_legacy_transaction() {
        let bytes = signed(&message_body());
        let expected = NAMED.map(|(key, writable)| use_of(key, writable));
        assert_eq!(accounts(&bytes, &[]).unwrap(), expected);
        assert!(first_signature(&bytes).is_some());
    }

    #[test]
    fn reads_accounts_from_lookup_tables() {
        let mut message = vec![0x80];
        message.extend(message_body());
        // One table, with one writable and one read-only entry.
        message.push(1);
        message.extend([50; 32]);
        message.extend([1, 0, 1, 1]);
        let bytes = signed(&message);

        let mut expected = NAMED.map(|(key, writable)| use_of(key, writable)).to_vec();
        expected.extend([use_of(60, true), use_of(61, false)]);
        assert_eq!(accounts(&bytes, &[[60; 32], [61; 32]]).unwrap(), expected);
        assert_eq!(accounts(&bytes, &[]), None);
    }

    #[test]
    fn rejects_malformed_bytes() {
        let bytes = signed(&message_body());
        assert_eq!(accounts(&[], &[]), None);
        assert_eq!(accounts(&bytes[..bytes.len() - 1], &[]), None);
        assert_eq!(first_signature(&[0; 100]), None);
    }
}
