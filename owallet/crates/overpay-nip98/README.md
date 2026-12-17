# overpay-nip98

NIP-98 HTTP authentication for [Overpay](https://overpay.com): sign each
request with a Nostr key (a kind-27235 event, BIP-340 signature) instead of
sending an API key. [`overpay-sdk`](https://crates.io/crates/overpay-sdk)
uses it for `Auth::Nip98`.

```sh
cargo add overpay-nip98
```

```rust
use overpay_nip98::{Nip98Signer, SecretKey};

let key = SecretKey::from_bytes([7u8; 32]).unwrap();
let header = key.sign_nip98("https://overpay.com/api/v1/orders", "GET").unwrap();
assert!(header.starts_with("Nostr "));
```

Overpay accepts an event up to 60 seconds old, so sign each request, and
each retry, when it is sent.

- Developer docs: <https://overpay.com/docs>
- API reference: <https://docs.rs/overpay-nip98>

Licensed under the MIT licence.
