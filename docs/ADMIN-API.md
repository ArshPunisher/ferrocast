# Ferrocast relay: admin API for the Control Center

The relay (`crates/relay`) serves the Control Center's Ferrocast tabs: Users, Subscriptions,
Payments, Give Pro, Codes, Pricing, Sales. Shapes mirror Hookline's `/internal/admin` and the
Control Center's existing page types (`control-center-web/src/lib/api.ts`) wherever Ferrocast
has the same thing. Code: `crates/relay/src/admin.rs` (guard, stats) and
`crates/relay/src/admin_pro.rs` (everything below).

## Access (every route)

- Base: `http://ferrocast-relay:8787` from a container on the relay's Docker network only.
- `Authorization: Bearer <RELAY_ADMIN_TOKEN>` (same token as `GET /admin/v1/stats`).
- Every **write** (POST/PUT) also needs `X-Admin-Email: owner@example.com` (the admin making
  the change). It is lower-cased and kept in the relay's `admin_audit` table with the change.
- At most 60 admin requests a minute, relay-wide (reads and writes together).
- Responses carry `Cache-Control: no-store`.
- Times in responses are UTC RFC 3339 strings (`"2026-10-20T10:00:00Z"`) or `null`.
  Times in requests: RFC 3339 (`"2026-10-20T10:00:00.000Z"`, any offset), Unix ms, or for
  `until`/`valid_until` a date `"2026-10-31"` (valid through the end of that UTC day).
- Money is always an integer in the currency's **minor unit**, and every row says its
  `currency`: `INR` in **paise** (Razorpay, India) or `USD` in **cents** (Paddle, everywhere
  else). Never add the two together: lists give a total per currency. Plan `pro`; periods
  `monthly`, `yearly`. Sale/code keys are `pro_monthly`, `pro_yearly`.
- Who bills a subscription is its `gateway`: `razorpay`, `paddle`, or `comp` (a free grant).
  Razorpay's and Paddle's subscription ids both start with `sub_`: tell them apart by
  `gateway`, never by the id.

### Errors

Always `{"error": {"code": "...", "message": "...", "hint": "..." | null}}`, never a bare 500.
(Unlike Hookline there is no `detail` field: read `error.message`.)

| Status | Codes | When |
|---|---|---|
| 400 | `admin_email_required`, `bad_json`, `bad_query` | missing/invalid `X-Admin-Email` on a write; body not a JSON object; bad query value |
| 401 | `unauthorized` | token missing or wrong (`WWW-Authenticate: Bearer`) |
| 403 | `internal_only` | came through Cloudflare / a proxy, or not from a private address |
| 404 | `not_found`, `unknown_install`, `unknown_price` | no such subscriber, grant, code, sale, install or price |
| 409 | `has_subscription`, `already_ended`, `code_taken`, `price_changed`, `sale_overlap`, `sale_over` | conflicts (see each route) |
| 415 | `unsupported_type` | body sent with a non-JSON `Content-Type` |
| 422 | `invalid_days`, `invalid_code`, `invalid_kind`, `invalid_percent`, `invalid_amount`, `invalid_dates`, `invalid_name`, `invalid_theme`, `unsupported_currency`, `unsupported`, `nothing_on_sale` | a field is wrong; `message` says which and the allowed range (`unsupported_currency`: anything but INR or USD, or a set price in a currency the sale doesn't cover) |
| 429 | `rate_limited` | over 60 a minute; `Retry-After` header |
| 502 | `razorpay_unavailable`, `paddle_unavailable` | Razorpay refused or didn't answer while making a plan, or Paddle while making a price (nothing was saved). A gateway that isn't set up on the relay is skipped instead (its price is made at checkout) |
| 503 | `admin_off`, `storage` | `RELAY_ADMIN_TOKEN` unset/too short; database busy |

## Privacy

The Pro tabs below are about subscriptions: the relay keeps only a keyed hash of the checkout
email (`email_on_file: true|false`). A subscription or grant that belongs to an account (bought
signed in, matched by email, or given to it) comes with that account's `email`, `name` (the
users list's `display_name`) and `account_id`; one only an install has (bought before
accounts) has `null` there. Install ids are shown masked (`"AbC1…"`); search accepts a full
install id, or part of an account's email or name. A "user" there is one Pro subscription (paid
`sub_…` or free grant `comp_…`), with `forever: true` for a grant until revoked.

Since 1.3 people may also have an **account** (free, Google or email sign-in, docs/ACCOUNTS.md).
Accounts have a verified email, shown in the Accounts tab (§ Accounts at the end).

---

## Reads

### `GET /admin/v1/users?q=&source=&gateway=&page=1&per_page=50`

Pro subscribers (unpaid checkouts left out). `q`: part of a subscription id, or a full install
id. `source`: `paid` | `grant` (optional). `gateway`: `razorpay` | `paddle` | `comp`
(optional, 400 `bad_query` otherwise). `per_page` 1..100.

```json
{
  "total": 2, "page": 1, "per_page": 50,
  "items": [
    {
      "id": "sub_Pq1x2y3z4a5b6c", "email": null, "email_on_file": true, "display_name": null,
      "auth_provider": "razorpay", "gateway": "razorpay", "source": "paid", "plan": "pro", "pro": true,
      "period": "monthly", "status": "active", "amount": 13900, "currency": "INR",
      "current_end": "2026-11-20T10:00:00Z", "access_until": "2026-11-23T10:00:00Z",
      "cancel_at_period_end": false, "refunded_at": null,
      "created_at": "2026-10-20T10:00:00Z", "jobs": 0, "accounts": 1, "installs": 1
    },
    {
      "id": "sub_01hxample0000000000000000", "email": "buyer@example.com", "email_on_file": true,
      "display_name": null, "auth_provider": "paddle", "gateway": "paddle", "source": "paid",
      "plan": "pro", "pro": true, "period": "yearly", "status": "past_due", "amount": 12900,
      "currency": "USD", "current_end": "2026-11-20T10:00:00Z", "access_until": "2026-11-23T10:00:00Z",
      "cancel_at_period_end": false, "refunded_at": null,
      "created_at": "2025-11-20T10:00:00Z", "jobs": 0, "accounts": 1, "installs": 1
    },
    {
      "id": "comp_Xy12ab34cd56", "email": null, "email_on_file": false, "display_name": null,
      "auth_provider": "grant", "gateway": "comp", "source": "grant", "plan": "pro", "pro": true,
      "period": null, "status": "active", "amount": null, "currency": "INR",
      "current_end": "2026-11-03T10:00:00Z", "access_until": "2026-11-03T10:00:00Z",
      "cancel_at_period_end": true, "refunded_at": null,
      "created_at": "2026-10-20T10:00:00Z", "jobs": 0, "accounts": 1, "installs": 1
    }
  ]
}
```

`plan` is `"pro"` when it gives Pro now, else `"free"`. `amount` is what the subscription is
charged each period (its checkout price, before tax; `null` for a grant) in `currency`.
`auth_provider` is the gateway (`razorpay`, `paddle`) or `grant`; `gateway` is the same with
`comp` for a grant. A Paddle subscription whose card failed is `past_due`: Pro lasts only
the 3-day grace after the last paid period, then stops.

### `GET /admin/v1/users/{id}`

One subscriber (`sub_…` or `comp_…`). 404 `not_found` if unknown.

```json
{
  "user": { "id": "sub_Pq1x2y3z4a5b6c", "email": null, "email_on_file": true, "display_name": null,
            "auth_provider": "razorpay", "created_at": "2026-10-20T10:00:00Z" },
  "subscription": { "id": "sub_Pq1x2y3z4a5b6c", "gateway": "razorpay", "source": "paid", "pro": true, "period": "monthly",
                    "status": "active", "amount": 13900, "list_amount": 19900, "currency": "INR",
                    "code": "DIWALI30", "sale_id": null, "current_end": "...", "access_until": "...",
                    "cancel_at_period_end": false, "refunded_at": null, "created_at": "..." },
  "subscriptions": [ /* SubscriptionRow (below); [] for a grant */ ],
  "entitlements": [ /* Grant (below); [] for a paid subscription */ ],
  "payments": [ { "payment_id": "pay_...", "gateway": "razorpay", "amount": 13900, "tax": 0,
                  "currency": "INR", "paid_at": "...", "refunded": 0, "pending_refunds": 0 } ],
  "refunds": [ { "refund_id": "rfnd_...", "payment_id": "pay_...", "amount": 13900, "currency": "INR",
                 "status": "processed", "refunded_at": "..." } ],
  "installs": [ { "install": "AbC1…", "current": true, "linked_at": "...", "last_seen": "..." } ],
  "redemptions": [ { "code": "DIWALI30", "kind": "discount", "redeemed_at": "..." } ],
  "team": null
}
```

### `GET /admin/v1/subscriptions?status=&gateway=`

Paid subscriptions only (grants are under `/grants`), newest first, at most 500. Without
`status`, unpaid checkouts (`created`) are left out. `status` must be one of:
`created authenticated active pending past_due halted paused cancelled completed expired`
(else 400); `past_due` is Paddle's (a renewal it is retrying), and Paddle's `canceled` is
stored and shown as `cancelled`. `gateway`: `razorpay` | `paddle` (optional; `comp` has no rows
here, grants are under `/grants`).

Grant, revoke and refund actions are not wired to Paddle: refund a Paddle payment in Paddle's
dashboard (the relay picks the adjustment up by webhook).

```json
[
  { "gateway": "razorpay", "gateway_subscription_id": "sub_Pq1x2y3z4a5b6c", "plan": "pro", "period": "monthly",
    "status": "active", "amount": 13900, "list_amount": 19900, "currency": "INR",
    "current_end": "2026-11-20T10:00:00Z", "access_until": "2026-11-23T10:00:00Z",
    "cancel_at_period_end": false, "refunded_at": null, "code": "DIWALI30", "sale_id": null,
    "installs": 1, "created_at": "2026-10-20T10:00:00Z" }
]
```

### `GET /admin/v1/payments?days=30&refunded_only=false&gateway=`

Charges in the last `days` (1..3650) with their refunds. Same shape as TransformX's payments
page (`Payments`). `refunded` = processed refunds (minor units); `pending_refunds` = count.
`gateway`: `razorpay` | `paddle` (optional). `amount` is what the buyer was charged, tax
included; `tax` is the part of it that is tax (Paddle collects it; always 0 for Razorpay).
`totals` has one row per currency, so rupees and dollars are never added together:
`gross` = sum of `amount`, `tax` its tax part, `net` = `gross` − `refunded`.

```json
{
  "payments": [
    { "payment_id": "pay_...", "gateway": "razorpay", "email": null,
      "subscription_id": "sub_...", "plan": "pro", "period": "monthly", "amount": 19900, "tax": 0,
      "currency": "INR", "paid_at": "2026-10-20T10:00:00Z", "refunded": 0, "pending_refunds": 0,
      "last_refund_at": null, "plan_ended_at": null },
    { "payment_id": "txn_01h...", "gateway": "paddle", "email": null,
      "subscription_id": "sub_01h...", "plan": "pro", "period": "yearly", "amount": 15222, "tax": 2322,
      "currency": "USD", "paid_at": "2026-10-21T10:00:00Z", "refunded": 0, "pending_refunds": 0,
      "last_refund_at": null, "plan_ended_at": null }
  ],
  "totals": [ { "currency": "INR", "payments": 1, "gross": 19900, "tax": 0, "refunded": 0, "net": 19900 },
              { "currency": "USD", "payments": 1, "gross": 15222, "tax": 2322, "refunded": 0, "net": 15222 } ],
  "unmatched_refunds": []
}
```

Refunds are copied from Razorpay whenever the relay checks a payment's refunds (refund
webhooks and the daily re-check), so refunds made before this release don't show. Paddle's
refunds and chargebacks come from its adjustments, the same way (webhook and daily re-check);
a full one ends Pro at once.

### `GET /admin/v1/grants`

Free Pro grants (`comp_…`), newest first.

```json
[
  { "id": "comp_Xy12ab34cd56", "plan": "pro", "source": "admin", "code": null,
    "created_by": "owner@example.com", "note": "Giveaway winner", "install": "AbC1…",
    "active": true, "starts_at": "2026-10-20T10:00:00Z", "ends_at": "2026-11-03T10:00:00Z",
    "revoked_at": null, "created_at": "2026-10-20T10:00:00Z",
    "history": [ { "kind": "grant", "source": "admin", "code": null, "actor": "owner@example.com",
                   "note": "Giveaway winner", "days": 14, "until": "2026-11-03T10:00:00Z",
                   "at": "2026-10-20T10:00:00Z" } ] }
]
```

`source`: `admin` (Control Center), `code` (redeemed in the app; `code` says which), `cli`
(`deploy/pro-grant.sh`), or `unknown` for grants made before this release.

### `GET /admin/v1/codes`

`Code[]` (Control Center type), newest first.

```json
[
  { "id": "FRIENDS-7K2M", "code": "FRIENDS-7K2M", "kind": "grant", "plan": "pro",
    "duration_days": 14, "percent_off": null, "applies_period": null, "max_redemptions": 50,
    "valid_until": "2026-12-31T23:59:59Z", "allowed_emails": null, "active": true,
    "note": "Discord friends", "created_by": "owner@example.com",
    "created_at": "2026-10-20T10:00:00Z", "used": 3 },
  { "id": "DIWALI30", "code": "DIWALI30", "kind": "discount", "plan": "pro",
    "duration_days": null, "percent_off": 30, "applies_period": "monthly",
    "max_redemptions": null, "valid_until": null, "allowed_emails": null, "active": true,
    "note": null, "created_by": "owner@example.com", "created_at": "...", "used": 1 }
]
```

`used`: grant codes = redemptions; discount codes = checkouts paid with it (an unpaid checkout
holds a use for two days, then gives it back).

### `GET /admin/v1/pricing`

```json
{
  "prices": [
    { "plan": "pro", "period": "monthly", "currency": "INR", "gateway": "razorpay", "amount": 19900,
      "default": true, "gateway_ready": true, "changed_by": null, "changed_at": null, "sale_amount": 13900 },
    { "plan": "pro", "period": "yearly", "currency": "INR", "gateway": "razorpay", "amount": 199900,
      "default": true, "gateway_ready": true, "changed_by": null, "changed_at": null, "sale_amount": null },
    { "plan": "pro", "period": "monthly", "currency": "USD", "gateway": "paddle", "amount": 1300,
      "default": true, "gateway_ready": true, "changed_by": null, "changed_at": null, "sale_amount": null },
    { "plan": "pro", "period": "yearly", "currency": "USD", "gateway": "paddle", "amount": 12900,
      "default": true, "gateway_ready": true, "changed_by": null, "changed_at": null, "sale_amount": null }
  ],
  "history": [ { "id": "price_...", "plan": "pro", "period": "monthly", "currency": "INR",
                 "amount": 24900, "active": false, "created_by": "owner@example.com",
                 "created_at": "...", "retired_at": "..." } ],
  "gateways": { "INR": true, "USD": true },
  "sales_open": false,
  "sales": [ /* Sale (below) */ ],
  "themes": ["violet", "sunset", "emerald", "midnight", "festive"],
  "now": "2026-10-20T10:00:00Z"
}
```

Four prices: INR (paise, Razorpay) first, then USD (cents, Paddle). `amount` is the list
price (USD is before tax: Paddle adds the buyer's VAT or sales tax at checkout); `default:
true` means never changed (the relay's built-in price: ₹399 / ₹3,999 and US$13 / US$129).
`gateway_ready`: the gateway has a plan or price for that amount (otherwise one is made at the
next checkout). `gateways`: whether Razorpay (`INR`) and Paddle (`USD`) are set up on the relay
at all (`deploy/paddle-keys.sh`); an off gateway still lets you save its prices. `sale_amount`:
today's price under the live sale in that currency, or `null`. `history` has every price
change in both currencies, newest first.

### `GET /admin/v1/audit?limit=100`

Every admin change, newest first (`limit` 1..500).

```json
[ { "id": 7, "at": "2026-10-20T10:00:00Z", "actor": "owner@example.com", "action": "price.set",
    "target": "pro_monthly", "detail": { "amount": 24900, "was": 19900 } } ]
```

Actions: `grant.create`, `grant.revoke`, `code.create`, `code.disable`, `price.set`,
`sale.create`, `sale.update`, `sale.stop`. A `price.set` has `currency` in its `detail`; its
`target` is `pro_monthly` for INR and `pro_monthly:USD` for USD.

---

## Writes (all need `X-Admin-Email`)

### Give Pro: `POST /admin/v1/grants`

```json
{ "install_id": "AbC1dEf2gHi3jKl4", "days": 14, "note": "Giveaway winner" }
```

`days` 1..90 (a grant never reaches more than 90 days past now; granting again extends), or
`"forever": true` instead (until revoked; its `ends_at` is `9999-12-31T23:59:59Z`, and days
given later never shorten it). `plan`, if sent, must be `"pro"`. Hookline's `email` is refused
with 422 `unsupported` (give an account Pro on its own route). The install id is the part
before the dot of the app's relay-install secret.

→ 201 `{ "id": "comp_Xy12ab34cd56", "plan": "pro", "starts_at": "...", "ends_at": "...", "forever": false, "extended": false }`

Errors: 404 `unknown_install`; 409 `has_subscription` (that install pays for Pro; nothing
changed); 422 `invalid_days`.

### Revoke: `POST /admin/v1/grants/{id}/revoke` (alias `POST /admin/v1/entitlements/{id}/revoke`)

Ends a `comp_…` grant now. → 200 `{ "id": "comp_...", "revoked_at": "..." }`.
404 `not_found` (unknown, or a paid `sub_…`); 409 `already_ended`.

### Codes: `POST /admin/v1/codes`

```json
{ "kind": "grant", "days": 14, "code": "FRIENDS", "prefix": "", "max_uses": 50,
  "until": "2026-12-31", "note": "Discord friends" }
{ "kind": "discount", "percent_off": 30, "period": "monthly", "code": null, "prefix": "DIWALI-",
  "max_uses": 100, "until": null, "note": null }
```

- `kind`: `grant` (free Pro for `days` 1..90, redeemed in the app) or `discount`
  (`percent_off` 1..90 off the list price at checkout; `period` `monthly` | `yearly` | null
  for both). Hookline's `plan` (must be `"pro"`) and `valid_until` (same as `until`) are accepted.
- `code`: 4..32 letters, digits, dashes, stored upper-case. Empty → `prefix` + 8 random characters.
- `max_uses` ≥ 1 or null (unlimited). `until`: last valid day, or null.

→ 201 the `Code` object (as in GET). 409 `code_taken`; 422 for a bad field.

How a discount works: checkout makes the subscription on a Razorpay plan (India) or a Paddle
price (everywhere else) for the discounted amount (made through the gateway's API, free, once
per amount, and also made when the code is created so the first buyer doesn't wait; 502
`razorpay_unavailable` / `paddle_unavailable` if a gateway that is set up refuses, and the code
isn't saved). The percent applies to both currencies' list prices and rounds down to a whole
rupee or dollar. **The buyer keeps that price on every renewal** for the life of the
subscription. If a live sale is cheaper than the
code, the sale price is used and the code isn't counted. `max_uses` for discount codes is
checked at checkout and can be exceeded by one under exactly simultaneous checkouts.

### Disable a code: `POST /admin/v1/codes/{code}/disable`

→ 200 `{ "code": "FRIENDS", "active": false }`. 404 `not_found`. Already-disabled is fine (200).

### Price: `PUT /admin/v1/prices/pro/{monthly|yearly}/{INR|USD}`

```json
{ "amount": 24900, "expected_amount": 19900 }
```

INR: `amount` 100..1,499,999 paise (under ₹15,000: RBI's no-OTP e-mandate limit). USD:
`amount` 100..50,000 cents (US$1 to US$500), before tax.
`expected_amount` (optional) is the price the editor saw: 409 `price_changed` if it differs.
The relay first makes the gateway's plan (INR, Razorpay) or price (USD, Paddle) for the new
amount (502 `razorpay_unavailable` / `paddle_unavailable` if that gateway is set up and fails;
nothing saved; a gateway that isn't set up on the relay is skipped). **Only new checkouts pay
the new price; existing subscribers keep theirs.**
Same amount as now → 200, nothing changes. Other plan/period/currency → 404 `unknown_price`.

→ 200 `{ "id": "price_...", "plan": "pro", "period": "monthly", "currency": "INR", "gateway": "razorpay",
"amount": 24900, "active": true, "gateway_ready": true, "created_by": "owner@example.com", "created_at": "...", "retired_at": null }`

### Sales: `POST /admin/v1/sales`, `PUT /admin/v1/sales/{id}`, `POST /admin/v1/sales/{id}/stop`

Body (the Control Center's `SaleBody`):

```json
{
  "name": "Diwali 2026", "headline": "30% off Pro for Diwali", "message": null,
  "discounts": { "pro_monthly": 30, "pro_yearly": 25 },
  "prices": { "pro_yearly": 149900 },
  "prices_by_currency": { "USD": { "pro_yearly": 9900 } },
  "currencies": ["INR", "USD"],
  "starts_at": "2026-10-28T00:00:00.000Z", "ends_at": "2026-11-05T00:00:00.000Z",
  "show_countdown": true, "show_banner": false, "theme": "festive"
}
```

- `currencies`: `["INR"]`, `["USD"]` or `["INR","USD"]`: where the sale applies. Left out: a
  new sale is INR's only, an updated one keeps its currencies. Anything else: 422
  `unsupported_currency`. Buyers outside a sale's currencies pay list price.
- `discounts`: percent 1..90 per key, applied to **every** currency the sale covers. Optional
  set prices instead of a percent (they win over `discounts` for that key): `prices` is INR's
  (paise), `prices_by_currency` has any currency's (`{"USD": {"pro_yearly": 9900}}`, cents,
  US$1..US$500; a currency the sale doesn't cover is 422 `unsupported_currency`). Hookline's
  `percent_off` + `periods` also work. At least one plan must be on sale (422 `nothing_on_sale`).
- Percent prices round down to a whole rupee or dollar (₹399 − 30% = ₹279; US$13 − 30% = US$9).
- `starts_at` null = now; `ends_at` null = until stopped; `ends_at` must be after `starts_at`
  and in the future. `plans` (if sent) only `["pro"]`.
- Two sales can't overlap in time: 409 `sale_overlap`.
- Updating or stopping an ended/stopped sale: 409 `sale_over`.
- Razorpay plans (INR) and Paddle prices (USD) for the sale prices are made on save (502
  `razorpay_unavailable` / `paddle_unavailable` if a gateway that is set up fails; nothing saved).
- **Buyers during the sale keep the sale price on renewals** (their subscription is on the
  sale's plan); when it ends, new checkouts go back to the list price.

→ 201 (create) / 200 (update, stop), a `Sale`:

```json
{
  "id": "sale_...", "name": "Diwali 2026", "headline": "30% off Pro for Diwali", "message": null,
  "percent_off": 30, "discounts": { "pro_monthly": 30, "pro_yearly": 25 },
  "prices": { "pro_yearly": 149900 }, "prices_by_currency": { "USD": { "pro_yearly": 9900 } },
  "amounts": { "pro_monthly": 13900, "pro_yearly": 149900 },
  "amounts_by_currency": { "INR": { "pro_monthly": 13900, "pro_yearly": 149900 },
                           "USD": { "pro_monthly": 900, "pro_yearly": 9900 } },
  "plans": ["pro"], "periods": ["monthly", "yearly"], "currencies": ["INR", "USD"],
  "starts_at": "...", "ends_at": "...", "stopped_at": null,
  "show_countdown": true, "show_banner": false, "theme": "festive",
  "state": "scheduled", "created_by": "owner@example.com", "updated_by": "owner@example.com",
  "created_at": "...", "updated_at": "..."
}
```

`state`: `scheduled` | `live` | `ended` | `stopped`. `amounts`: today's INR sale price per key
at the current list prices (as before Paddle); `amounts_by_currency`: the same for every
currency the sale covers. `percent_off` is the largest percent off in any of them.

---

## Public and app routes (not admin; for reference)

### `GET /v1/pro/prices` (no auth)

For the website. `Cache-Control: private, max-age=60` (the answer depends on the visitor's
country, so a shared cache such as Cloudflare must not keep it); CORS for
`https://ferrocast.clearcraftlabs.com` (and `localhost:4321` for the site's dev server);
120 a minute per address.

```json
{
  "prices": { "currency": "INR", "monthly": 13900, "yearly": 199900 },
  "list_prices": { "currency": "INR", "monthly": 19900, "yearly": 199900 },
  "sale": { "id": "sale_...", "name": "Diwali 2026", "headline": "30% off Pro for Diwali",
            "message": null, "ends_at": 1793750400000, "show_countdown": true,
            "show_banner": false, "theme": "festive", "percent_off": 30,
            "was": { "monthly": 19900 } },
  "sales_open": true
}
```

`prices` = what a buyer pays now. `sale` is `null` with no live sale. `was` lists only the
plans the sale lowers. `ends_at` is Unix ms (or null).

These top-level fields stay in rupees for the apps and site pages from before Paddle. New
fields: `country` (Cloudflare's `CF-IPCountry`, read per request, never stored; `null`
without it), `recommended_gateway` (`razorpay` for `IN`, else `paddle`; falls back to the one
that is set up, `null` with neither) and `gateways`:

```json
"gateways": {
  "razorpay": { "available": true, "currency": "INR", "prices": { "currency": "INR", "monthly": 19900, "yearly": 199900 },
                "list_prices": { }, "sale": null },
  "paddle":   { "available": true, "currency": "USD", "env": "live", "client_token": "live_...",
                "prices": { "currency": "USD", "monthly": 1300, "yearly": 12900 },
                "list_prices": { }, "sale": null }
}
```

Paddle amounts are US cents before tax; Paddle adds the buyer's tax at checkout. `env` and
`client_token` (Paddle's public client-side token, not a secret) are only there when Paddle
is set up. A sale shows in a gateway only when it covers that gateway's currency.

### `GET /v1/pro/status` (install auth)

Unchanged, plus: `prices` are now the effective prices (sale applied), and new
`list_prices` and `sale` (same shapes as above). With Paddle: `gateway` (`razorpay`, `paddle`
or `comp`, for the subscription), `currency`, `country`, `recommended_gateway` and
`gateways` (as above), and `status` can be `past_due` (Paddle is retrying a renewal; Pro
keeps working for the 3-day grace, then stops).

### `POST /v1/pro/redeem` `{ "code": "FRIENDS" }` (install auth)

10 an hour per install, 30 per address. A **grant** code gives (or extends) free Pro and
answers the Pro status plus
`"redeemed": { "code": "FRIENDS", "kind": "grant", "days": 14, "until": 1793750400000, "extended": false }`.
A **discount** code changes nothing and answers what it does, for the app to pass to checkout:

```json
{ "kind": "discount", "code": "DIWALI30", "percent_off": 30, "applies_period": "monthly",
  "valid_until": null, "currency": "INR",
  "prices": { "monthly": { "list": 19900, "amount": 13900, "code_applies": true },
              "yearly": { "list": 199900, "amount": 199900, "code_applies": false } },
  "by_currency": { "INR": { "currency": "INR", "prices": { } },
                   "USD": { "currency": "USD", "prices": { "monthly": { "list": 1300, "amount": 900, "code_applies": true } } } } }
```

`currency` and `prices` stay rupees for older apps; `by_currency` has the same for both.

Errors: 404 `code_not_found` (unknown or disabled), 410 `code_expired`, 409 `code_used_up`,
409 `already_redeemed` (this install used it), 409 `already_pro` (this install pays for Pro),
422 `invalid_code`, 429 `rate_limited`.

### `POST /v1/pro/checkout` `{ "plan", "email", "code"? }`

Optional `code` (a discount code), optional `gateway` (`razorpay` or `paddle`; left out means
Razorpay, so older apps work; anything else is 422 `invalid_gateway`). Answers as before plus
`list_amount`, `sale`, `code`, `code_applied`, `gateway`. `amount` is what the buyer pays
each period (paise for Razorpay, US cents before tax for Paddle). A Paddle checkout answers
`subscription_id: null` and a `transaction_id` (`txn_...`); its `checkout_url` is Ferrocast's
own page on the website. 503 `paddle_unavailable` when Paddle isn't set up. Code errors as for redeem, plus
422 `grant_code` (a free-Pro code: redeem it instead) and 422 `code_not_for_plan`.

## What the owner runs

Paddle (buyers outside India) is optional and off until the owner runs
`deploy/paddle-keys.sh` on the server (keys are typed there only; `--status` shows what is
set without printing secrets, `--disable` turns Paddle off). The admin API shows its state in
`GET /admin/v1/stats` (`billing.paddle_env`, `billing.paddle_ready`) and in `gateways` on
`GET /admin/v1/pricing`. Until it is on, the dollar prices can still be set and saved here;
their Paddle prices are then made at the first checkout. The relay's database migrates
itself on start (a copy is taken first). Deploy as usual: after the "Build relay" workflow
passes, `gh workflow run relay-deploy.yml` in the ferrocast repo.

## Accounts (1.3)

Code: `crates/relay/src/accounts/admin.rs`. Same access rules as everything above (Docker
network only, bearer token, 60 a minute, `X-Admin-Email` on writes, every write in
`admin_audit` as `account.grant`, `account.revoke`, `account.sign_out`, `account.disable`,
`account.enable`). An account's id looks like `ac_0123…` (35 characters).

### `GET /admin/v1/accounts?q=&plan=&status=&page=1&per_page=50`

`q`: part of the email or name, or a full account id. `plan`: `pro` | `free` (Pro right now,
paid or free grant). `status`: `active` | `disabled`. Newest first.

```json
{ "total": 1, "page": 1, "per_page": 50, "items": [ {
  "id": "ac_…", "email": "asha@example.com", "name": "Asha", "avatar_url": "https://…" ,
  "created_at": "2026-10-21T10:00:00Z", "last_seen_at": "2026-10-21T11:00:00Z",
  "disabled": false, "disabled_at": null,
  "plan": "pro", "pro_source": "subscription",
  "providers": ["google", "email"], "pcs": 1, "sessions": 2 } ] }
```

`pro_source`: `subscription` | `grant` | `null`. `pcs`: signed-in PCs now; `sessions`: active sessions.

### `GET /admin/v1/accounts/{id}`

The list row plus:

- `identities`: `[{ provider: "google"|"email", email, created_at, last_used_at }]`
- `sessions` (last 50, newest use first): `[{ id, kind: "app"|"web", label, install: "AbC1…"|null,
  created_at, last_used_at, expires_at, revoked_at, revoked_by: "user"|"admin:<email>"|null, active }]`
- `installs` (PCs ever signed in): `[{ install: "AbC1…", first_at, last_at, signed_in }]`
- `subscriptions` (paid, belonging to the account): `[{ id: "sub_…", gateway: "razorpay"|"paddle", currency,
  plan, status, pro, current_end, access_until, cancel_at_period_end, refunded_at,
  linked_by: "checkout"|"email_match", linked_at }]`
- `duplicate_active` (bool) and `duplicate_active_subscriptions` (ids): more than one paid
  subscription giving Pro to this account (for example one on each gateway). Nothing merges
  or cancels them by itself; look and refund or cancel one by hand
- `grants` (free Pro given to the account): same fields plus `history` (as in Give Pro)
- `codes_used`: `[{ code, kind, used_at }]` (by the account, its subscriptions or its PCs)

404 `not_found` for an unknown id.

### `POST /admin/v1/accounts/{id}/grant` `{ "days": 1..90 | "forever": true, "note"? }` → 201

Gives (or extends) free Pro to the account, capped at 90 days from now (like Give Pro on an
install), or forever (until revoked; days given later never shorten it). It reaches the
account's 3 most recently signed-in PCs and the web dashboard. The account's `grants` say
`forever` too.

```json
{ "id": "comp_…", "account_id": "ac_…", "plan": "pro", "starts_at": "…", "ends_at": "…", "forever": false, "extended": false }
```

409 `has_subscription` when the account pays for Pro; 422 `invalid_days`, `invalid_text`.

### `POST /admin/v1/accounts/{id}/revoke` → 200

Ends the account's free Pro now: `{ "account_id", "revoked": ["comp_…"], "revoked_at" }`.
409 `already_ended` when none is running (paid subscriptions are cancelled or refunded in Razorpay).

### `POST /admin/v1/accounts/{id}/sign-out` → 200

Ends every session (app and web) now: `{ "account_id", "sessions_ended": 2 }`. The account's
PCs lose account Pro until they sign in again; their own subscriptions are untouched.

### `POST /admin/v1/accounts/{id}/disable` `{ "reason"? }` / `POST …/enable` → 200

Disable: signed out everywhere, sign-in refused (403 `account_disabled`), no account Pro on its
PCs, the web dashboard refused. The app keeps working without the account. Enable undoes it
(sessions stay ended). Both answer the list row.

### `GET /admin/v1/accounts/stats?days=30`

`days` 1..365 (the sign-up window).

```json
{
  "accounts": { "total": 120, "active_7d": 40, "active_30d": 75, "disabled": 1 },
  "signups": { "days": 30, "per_day": [ { "date": "2026-10-21", "count": 4 } ], "in_window": 37 },
  "pro": { "accounts_pro_now": 12, "accounts_paying_now": 9 },
  "conversion": { "paid_ever": 11, "rate_all_time": 0.0917, "window_signups": 37, "window_paid": 3,
                  "rate_window": 0.0811 },
  "now": "2026-10-21T12:00:00Z"
}
```

`active_*`: used the app or the web within the days. `paid_ever`: accounts with a paid
subscription (Razorpay or Paddle) that was charged at least once. `rate_*`: a fraction (0..1, 4 decimals) or `null`
with nothing to divide by. `per_day` has one entry per UTC day, oldest first, zeros included.

## Pro in 1.4 (for the Control Center)

What Pro adds in 1.4, as the plans page, Settings › Pro and the site list it:

| Pro feature | Free |
|---|---|
| **YouTube from the cloud**: YouTube chat and the bot run on the relay with the PC off, or with no PC (the web dashboard's Account page), within a fair share of Google's daily quota | YouTube works in the app on the PC |
| **Smart moderation**: second looks at doubtful chat in English, Hindi and Hinglish, as suggestions, and (if switched on) automatic short timeouts with Undo; never a ban on its own | The app's own filters, panic mode and ban lists |
| **Smart replies** from facts the streamer approved, and a written **stream recap** | Commands, timers, auto-replies, the recap page |
| **A year of stream insights**: charts per stream, best times, top supporters, CSV | The last **30 days** with a free account |

Everything Pro had before 1.4 stays in Pro (the 24/7 cloud bot, dashboard from anywhere,
Ferrocast voices, cloud backups, the Discord bot, the weekly email, tip branding, goal and
own address).

**New in `GET /admin/v1/stats` `usage`** (docs/API.md §9.9): `smart { provider, calls_today,
daily_cap, resting, resets_at }` (the free-tier model's calls today relay-wide; `resting`: the
cap or the provider's free allowance is used up until `resets_at`), and `history {
free_accounts, pro_subscriptions }` (how many keep stream history). Counts only, as before.

**Also in `usage`** (relay-wide, every subscription together): `youtube { units_today,
daily_cap, resets_at }`, the YouTube Data API units the cloud bot spent today (Google's
Pacific day, so `resets_at` is Pacific midnight) against `YOUTUBE_CLOUD_DAILY_UNITS`
(default 9,000; `daily_cap` is `null` while YouTube from the cloud is off), and `mail {
sent_today, daily_budget, resets_at }`, the emails sent through Brevo today (UTC; confirm
emails and weekly reports) against `MAIL_DAILY_BUDGET` (default 270, under Brevo's free 300).

**What the owner runs**: `deploy/pro-keys.sh --ai` on the server (deploy/README.md, "smart
features"); Google verification for YouTube (docs/GOOGLE-VERIFICATION.md). No migration: 1.4's
Pro features store only counters (`quota_usage`) and reuse existing tables.

## Crash reports (3.8.1)

Opt-in crash and error reports from the app (`POST /v1/crash-reports`, install auth; the
app's side is docs/API.md § "Crash reports") and the owner's read side for the Control Center.
Code: `crates/relay/src/crash/`. Same guard as every admin route (Docker network only, bearer
token, 60 a minute). Reads need no `X-Admin-Email`; `DELETE` takes it when sent (it goes to
`admin_audit`) but doesn't require it.

**Decisions the contract left open**

- `signature` is **lowercase hex**, 8 to 128 characters (the app sends 32). Safe in a URL and
  in the Control Center's id validator.
- Ids: a report id is `cr_` + 32 lowercase hex characters. `latest_report_id` is a report id
  (or `null` when a signature has none).
- All times are Unix milliseconds integers (`*_ms`), like the contract, not RFC 3339.
- An unknown or malformed signature or report id is **404** with `{error:{code:"not_found",…}}`.
- A report whose bundle was removed (only the newest 3 per signature are kept, 90 days; also
  evicted at the 2 GB storage cap) still shows in the detail; its `/text` and `/bundle` answer
  **404** `{error:{code:"bundle_removed",…}}`. A bundle that can't be unpacked is **422**
  `bundle_unreadable` (download the raw one).
- **Cursor** (`next` / `before`): `"<last_seen_ms>:<signature>"` of the last item of the page;
  opaque to the Control Center, tie-safe (same millisecond orders by signature). Items are
  newest `last_seen_ms` first, then signature descending. `next` is `null` on the last page.
- `totals`: `reports` is every report ever counted (the sum of `count`), `signatures` how many
  there are, `bytes` the bundles kept now. They are not affected by the filters.
- `installs`: how many different installs sent that signature (counted from keyed hashes).
- `versions` and `os` list the values seen, most recently seen first (at most 50).
- `q` matches the title (case-insensitive) or the exact signature text.
- Bad `kind`, `limit` (1 to 200, default 50) or `before` is 400 `bad_query`.
- Extra route not in the contract: `GET /admin/v1/crash-reports/reports/{id}/bundle`, the raw
  stored gzip as `application/octet-stream` with `Content-Disposition: attachment`.

### `GET /admin/v1/crash-reports?kind=&version=&q=&limit=50&before=`

```json
{ "items": [{ "signature": "0123…", "kind": "crash|error|unclean_exit|hang",
              "title": "first line of the first report's message", "count": 5, "installs": 3,
              "first_seen_ms": 1, "last_seen_ms": 2, "versions": ["3.8.2", "3.8.1"],
              "os": ["windows 11"], "latest_report_id": "cr_…" }],
  "next": "1700000000000:0123…" , "totals": { "reports": 9, "signatures": 4, "bytes": 123456 } }
```

### `GET /admin/v1/crash-reports/{signature}`

`{ signature, kind, title, count, installs, first_seen_ms, last_seen_ms, versions: [string],
os: [string], reports: [{ id, received_ms, version, os, arch, kind, cause_codes: [string],
message, size_bytes, install_hash }] }`, the newest 50 reports. `versions` and `os` are the
same as in the list row (every value seen for the signature, most recently seen first, at
most 50), not only those of the 50 reports shown. `install_hash` is a 64-character hex HMAC-SHA256 of
the install id under a key only the relay has: the same install always gives the same value,
the id is never shown or stored with a report. Every string is client-supplied: show it as
text, never as HTML. `message` may hold line breaks.

### `GET /admin/v1/crash-reports/reports/{id}/text[?download=1]`

The bundle as readable text (`SUMMARY`, `report.json`, the trace and the logs, with section
headers): `200 text/plain; charset=utf-8`, `X-Content-Type-Options: nosniff`, `no-store`, a
`Content-Security-Policy: default-src 'none'; sandbox`, cut at 2 MB (a marker line says so; a
decompression bomb costs 2 MB, never more). With `?download=1` also `Content-Disposition:
attachment; filename="<id>.txt"`.

### `DELETE /admin/v1/crash-reports/{signature}`

→ 204: the signature, its counts, its report rows and its bundle files. 404 `not_found` if
there is none.

### The app's upload, for reference: `POST /v1/crash-reports`

See docs/API.md. Retention: bundles 90 days, metadata 1 year (hourly sweep). Storage: 2 GB of
bundles, oldest first out. New tables only (migration 18); no new env vars.


## Stream reports and Health

Opt-in per-stream health reports (`POST /v1/stream-reports`, `POST /v1/stream-reports/forget`, documented in `docs/API.md` § 9.12) and the Control Center's Health endpoints. Code: `crates/relay/src/stream_reports/`. Same guard as Crash reports (Docker/private network only `403 internal_only`, `Authorization: Bearer <RELAY_ADMIN_TOKEN>` `401 unauthorized`, 60/minute `429 rate_limited`, `503 admin_off`). Responses carry `Cache-Control: no-store`.

**Decisions and storage rules (migration 24)**

- Tables: `stream_reports` (one row per report, retained 90 days, capped at 500,000 rows oldest day first out) and `health_days (day, name, value, count)` (totals without any id, kept permanently).
- Hourly sweep (`stream_reports::sweep`): freezes days older than 15 days (`day < today - 15`) into `health_days` (`frozen`, `totals`, `people` day/week/28d, `os`, `platform`, `version`, `via`, `end`, `problem`, `problem_eligible`, `problem_people_day`), deletes rows older than 90 days (`day < today - 90`), and enforces the 500,000-row cap (a day is always frozen before its rows can be deleted). Freezing is idempotent; `health_days` keeps at most 50 distinct values per day per name, folding extras into `other`.
- Deleting a reporter (`POST /v1/stream-reports/forget`) deletes its rows from `stream_reports`, changing live unfrozen days while frozen `health_days` totals stay unchanged.
- People are counted as distinct `reporter_hash` values (one person with 25 failed starts counts as 1 person). Shares omit reports missing the required field or minimum sample size (`frames >= 1000`, `sent + dropped >= 100`); `null` when eligible count is 0.
- GitHub download counts: off by default; enabled only with `HEALTH_GITHUB_COUNTS=1`. Reads all pages of `GET /repos/ArshPunisher/ferrocast/releases` once per UTC day with plain `User-Agent: ferrocast-relay`, no auth token, 15 s timeout, and 4 MB per-page response size cap. Only installers count (`.dmg`, `.exe`, `.msi`, `.AppImage`, `.deb`, `.rpm`): not `latest.json` (every running app reads it to check for updates), the Mac self-update archive, signatures or checksums. Windows and AppImage self-updates download the same files as new users, so those are included. Failures are logged and write nothing (never a fake `0`).

### `GET /admin/v1/health/summary?days=30`

`days` 1..=90 (default 30, else `400 bad_query`).

```json
{
  "days": 30,
  "from": "2026-11-29",
  "to": "2026-12-28",
  "totals": { "streams": 120, "hours": 184.5, "people": 45, "people_7d": 28, "people_28d": 42, "downloads": 510 },
  "per_day": [
    { "day": "2026-11-29", "frozen": true, "streams": 4, "hours": 6.25, "people": 3, "people_7d": 12, "people_28d": 30, "downloads": 490, "new_downloads": null }
  ],
  "versions": [ { "value": "4.5.0", "streams": 90, "people": 35 } ],
  "os": [ { "value": "windows", "streams": 70, "people": 25 } ],
  "platforms": [ { "value": "twitch", "streams": 80, "people": 30 } ],
  "problems": [
    { "problem": "late_frames", "streams": 5, "eligible_streams": 100, "stream_share": 0.05, "people": 3, "eligible_people": 40, "people_share": 0.075 }
  ],
  "version_comparison": {
    "ready": true,
    "min_people": 20,
    "reason": null,
    "newest": { "version": "5.0.0", "people": 25, "streams": 60 },
    "previous": { "version": "4.4.1", "people": 22, "streams": 55 },
    "problems": [
      { "problem": "late_frames", "newest_people": 2, "newest_eligible_people": 24, "newest_share": 0.0833, "previous_people": 1, "previous_eligible_people": 20, "previous_share": 0.05, "delta": 0.0333 }
    ]
  }
}
```

People in `totals`, `problems` and the version comparison are distinct reporters whose reports are still kept, so somebody who had their reports deleted no longer counts there; streams, hours and each day's own people count stay as saved.

`version_comparison` compares the newest semver against the one immediately before it by **share of distinct people** with each problem. When fewer than two versions exist or either has fewer than 20 distinct people, `ready` is `false`, `problems` is `[]`, and `reason` explains why.

### `GET /admin/v1/health/problems?days=30&version=`

`days` 1..=90 (default 30), optional `version` (`400 bad_query` if malformed). Sorted worst first (`people DESC, streams DESC, problem ASC`).

```json
{
  "days": 30,
  "from": "2026-11-29",
  "to": "2026-12-28",
  "version": null,
  "total_streams": 120,
  "total_people": 45,
  "items": [
    {
      "problem": "failed_start",
      "streams": 10,
      "eligible_streams": 120,
      "stream_share": 0.0833,
      "people": 8,
      "eligible_people": 45,
      "people_share": 0.1778,
      "top_errors": [ { "value": "refused_key", "streams": 7, "people": 6 } ],
      "by_version": [ { "value": "4.5.0", "streams": 8, "people": 6 } ],
      "by_os": [ { "value": "windows", "streams": 7, "people": 5 } ]
    }
  ]
}
```

### `GET /admin/v1/health/reports?problem=&version=&os=&limit=50&before=`

Lists stored reports ordered newest day first, tie-safe (`ORDER BY day DESC, seq DESC`). `limit` 1..=200 (default 50). `before` cursor format `"<YYYY-MM-DD>:<seq>"` (opaque, tie-safe; bad filters or cursor -> `400 bad_query`).

```json
{
  "items": [
    {
      "id": "0123456789abcdef0123456789abcdef",
      "day": "2026-12-28",
      "reporter_hash": "…",
      "version": "4.5.0",
      "os": "macos",
      "os_version": "15.2",
      "arch": "aarch64",
      "gpu": "Apple M4",
      "gpu_vendor": "apple",
      "via": "ferrocast",
      "minutes": 95,
      "end": "normal",
      "problems": ["reconnects"],
      "platforms": ["twitch"]
    }
  ],
  "next": "2026-12-28:42"
}
```

### `GET /admin/v1/health/reports/{id}`

Returns the full stored report (`id`, `day`, `reporter_hash`, `schema`, `version`, `os`, `os_version`, `arch`, `cpu_cores`, `memory_gb`, `gpu`, `gpu_vendor`, `via`, `age_days`, `minutes`, `end`, `width`, `height`, `fps`, `vertical`, `encoder`, `codec`, `frames`, `late`, `skipped`, `engine_restarts`, `source_restarts`, `cpu_avg`, `cpu_peak`, `gpu_avg`, `gpu_peak`, `memory_peak_mb`, `destinations`, `problems`). Unknown or non-32-hex id -> `404 not_found`.
