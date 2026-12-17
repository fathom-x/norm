# overpay-sdk

The Rust client for the [Overpay](https://overpay.com) buyer API: listings,
orders, credits, spend sessions, quotes and checkout, with flows to place and
pay an order and wait for (or stream) what it delivers.

```sh
cargo add overpay-sdk
```

```rust,no_run
use overpay_sdk::{flows::OrderWaiter, Auth, Client, CreateOrder};

# async fn demo() -> Result<(), Box<dyn std::error::Error>> {
let client = Client::new("https://overpay.com")?;
let auth = Auth::Bearer("your-developer-key");
let order = CreateOrder::new("listing-id").buyer_note(r#"{"prompt":"hi"}"#);
let paid = client.create_paid_order(&order, 50, auth).await?;
let done = OrderWaiter::new(&client, &paid.order_id, auth).wait().await?;
println!("{}", done.snapshot["data"]["delivered_content"]);
# Ok(()) }
```

API errors carry the machine-readable `ErrorCode` (for example
`spend_limit_reached` when a developer key's spend limit is used up).

- Developer docs: <https://overpay.com/docs>
- Kickstart: <https://overpay.com/docs/kickstart>
- API reference: <https://docs.rs/overpay-sdk>
- Signing requests with a Nostr key instead of an API key: [`overpay-nip98`](https://crates.io/crates/overpay-nip98)

Licensed under the MIT licence.
