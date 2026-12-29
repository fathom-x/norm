use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::common::Cents;
use crate::generated::{
    CoinAmountStatus, CoinPaymentStatus, FulfillmentStatus, PaymentCurrency, PaymentOutcomeStatus,
    PaymentStatus, RefundStatus, RejectionReason, ServiceLeaseStatus,
};

/// A payment for one order. Send the exact decimal amount, including any identifying suffix.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoinPayment {
    pub currency: PaymentCurrency,
    pub amount: String,
    pub amount_usd_cents: Cents,
    pub expires_at: String,
    pub status: CoinPaymentStatus,
    pub amount_status: CoinAmountStatus,
    pub confirmations: u32,
    pub required_confirmations: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt11: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An order. List responses carry the summary fields; `orders().get` (and
/// a list by `ids`) adds the detail fields: the deliverable, inline or
/// offloaded, and a streaming seller's output so far.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub payment_status: PaymentStatus,
    pub fulfillment_status: FulfillmentStatus,
    pub product_title: String,
    pub free: bool,
    pub product_price_cents: Cents,
    pub product_price_usd: String,
    pub total_usd_cents: Cents,
    pub total_usd: String,
    /// What the buyer actually paid after refunds.
    pub settled_amount_cents: Cents,
    pub refunded_cents: Cents,
    pub refund_status: RefundStatus,
    pub fulfillment_error: Option<String>,
    /// What the buyer committed when the order was paid.
    pub authorized_cents: Option<Cents>,
    /// What the seller finally kept; `None` until it captures or rejects.
    pub captured_cents: Option<Cents>,
    pub released_cents: Option<Cents>,
    pub rejection: Option<Rejection>,
    pub spend_authorization_id: Option<String>,
    pub seller_revenue_cents: Cents,
    pub platform_fee_cents: Cents,
    pub platform_fee_usd: String,
    pub buyer_note: Option<String>,
    pub variant_key: Option<String>,
    /// The buyer's own label for the session the order belongs to, as set
    /// at creation ([`crate::CreateOrder::client_session_id`]).
    pub client_session_id: Option<String>,
    pub order_url: String,
    pub delivered_content_type: Option<String>,
    pub tracking_number: Option<String>,
    pub carrier: Option<String>,
    pub tracking_url: Option<String>,
    pub created_at: String,
    pub paid_at: Option<String>,
    pub delivered_at: Option<String>,
    pub expected_delivered_at: Option<String>,
    /// The seller's updated shipping estimate, present once a seller has
    /// pushed one (e.g. a purchase queued while its supplier is unfunded).
    /// It only ever moves later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_delivery_at: Option<String>,
    pub delivery_skew_seconds: Option<i64>,
    pub settlement_tx_hash: Option<String>,
    /// On a `service_renewal` order, the lease it bought another term of.
    #[serde(default)]
    pub renews_service_lease_id: Option<String>,
    /// The service lease this order provisioned or extended; `None` on
    /// ordinary orders and while a renewal's re-provision is pending.
    #[serde(default)]
    pub service_lease: Option<ServiceLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment: Option<CoinPayment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<OrderListingRef>,

    // ---- detail only ----
    /// The deliverable inline. Absent when offloaded to `delivered_content_url`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::double_option"
    )]
    pub delivered_content: Option<Option<String>>,
    /// Where an offloaded deliverable can be downloaded (no auth needed);
    /// see [`crate::Client::fetch_delivered_content`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_content_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_content_byte_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_content_filename: Option<String>,
    /// Sequence of the latest streamed chunk, while the seller streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_seq: Option<u64>,
    /// A streaming seller's output so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_content: Option<String>,

    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Order {
    /// The inline deliverable, if any.
    #[must_use]
    pub fn delivered_content(&self) -> Option<&str> {
        self.delivered_content.as_ref()?.as_deref()
    }

    /// Delivered, failed, cancelled or rejected: nothing more will happen.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.fulfillment_status.is_terminal()
    }
}

impl FulfillmentStatus {
    /// Statuses after which an order never changes again.
    pub const TERMINAL: &'static [FulfillmentStatus] = &[
        FulfillmentStatus::Delivered,
        FulfillmentStatus::Failed,
        FulfillmentStatus::Cancelled,
        FulfillmentStatus::Rejected,
    ];

    #[must_use]
    pub fn is_terminal(&self) -> bool {
        Self::TERMINAL.contains(self)
    }
}

/// The service lease an order provisioned or extended (a `service_lease`
/// listing). Renew it with [`crate::OrdersApi::renew`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceLease {
    pub id: String,
    pub status: ServiceLeaseStatus,
    /// What the service is, e.g. `http_logger`, `inbound_email`, `server`.
    pub kind: Option<String>,
    /// One term; a renewal extends the lease by this much.
    pub term_minutes: i64,
    /// How many times the lease has been extended in place.
    pub renewal_count: i64,
    pub started_at: Option<String>,
    pub expires_at: Option<String>,
    /// When an expired lease's feed is archived.
    pub read_only_until: Option<String>,
    /// The lapsed lease this one was re-provisioned to replace.
    pub renews_service_lease_id: Option<String>,
    /// Whether the order can be renewed.
    pub renewable: bool,
    /// Detail only: how to reach the resource (`{"type": "url", "url": …}`,
    /// an inbox, a server's connection details); null once expired.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::double_option"
    )]
    pub handle: Option<Option<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ServiceLease {
    /// Running, and so extended in place by a renewal.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            ServiceLeaseStatus::Active | ServiceLeaseStatus::Expiring
        )
    }

    /// The access handle, when the response carries one.
    #[must_use]
    pub fn handle(&self) -> Option<&Value> {
        self.handle.as_ref()?.as_ref()
    }
}

/// Why a seller rejected a paid order.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rejection {
    pub reason_code: RejectionReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_cents: Option<Cents>,
    /// The authorization the seller would accept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_authorization_cents: Option<Cents>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderListingRef {
    pub id: String,
    pub title: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::double_option"
    )]
    pub delivered_content_schema: Option<Option<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// How paying a new order with `pay: merchant_credits` went.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaymentOutcome {
    pub status: PaymentOutcomeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_redeemed_cents: Option<Cents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Paid outcomes: the balance left in the credits that paid the order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_cents: Option<Cents>,
    /// Paid outcomes: what is left of the key's spend limit (null without one).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::double_option"
    )]
    pub allowance_left_cents: Option<Option<Cents>>,
    /// Paid outcomes: when a daily spend limit starts again (null otherwise).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::double_option"
    )]
    pub resets_at: Option<Option<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl PaymentOutcome {
    /// Fully paid now, or already paid before.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        matches!(
            self.status,
            PaymentOutcomeStatus::FullyPaid | PaymentOutcomeStatus::AlreadyPaid
        )
    }
}

/// `POST /api/v1/orders`'s body: the order and, with `pay`, how paying went.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatedOrder {
    #[serde(rename = "data")]
    pub order: Order,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment: Option<PaymentOutcome>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

crate::response::data_envelope!(Order);
crate::response::data_envelope!(CoinPayment);
crate::response::whole_body!(CreatedOrder);
