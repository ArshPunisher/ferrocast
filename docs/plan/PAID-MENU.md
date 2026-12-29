# Paid Menu: fixed things viewers can ask for on the tip page

Pro. "Play one round with me ₹200", "Pick the next game ₹100", a sound. The money goes straight to
the streamer through the provider they already use. We take 0% and never touch it.
Second version, after Neon's review of 28 Dec 2026 (`notes/ideas-2026-12/neon-paid-menu.md`).

## Decisions
- **M1 Each item has a fixed code** (`M1`, `M2`, never reused). No order is made on our server
  before paying, so there is nothing to flood, expire or steal.
  - Stripe: `client_reference_id=M1`, sent back in the signed `checkout.session.completed`, with
    `prefilled_amount` in the smallest unit (pay-what-you-want links only).
  - Razorpay Payment Page: a field named "Item" (`?item=M1`), apart from the message box so a phone
    user can't wipe it, and the amount by its field's own lowercase, underscored label. Long
    `pages.razorpay.com` links only. Payment Links and `razorpay.me` can't carry a menu.
  - Ko-fi: not in the first version (no filled-in links, no refund notice). Its tips work as today.
- **M2 When it counts.** Signed notice, known code, item on, same currency, whole smallest units at
  least the price (or the price before a change, for 15 minutes). Anything else is a normal tip,
  never lost, never a request. If it carried a menu code, its words stay private (M8). The amount on the link is never trusted.
- **M3 One currency an item, one a page.** A link carries only a number, so the streamer says which
  currency each page charges in (`pages`; Razorpay starts as INR, Stripe as unknown) and an item has
  a button only where the two match. Before building: a Stripe test-mode payment with Adaptive Pricing on,
  to see which currency and amount the notice carries. Until then a mismatch is a plain tip.
- **M4 Matching is in `queue_tip`,** in the same step as today's `first_time`, and only adds the item
  to the payload. A retry gives the same answer because no code is ever used up.
- **M5 Two kinds.** *Ask*: the streamer does it and presses Done. *Sound*: one of the streamer's own
  files, through the alert queue (pause, quiet hours and moderation hold), by itself or after a yes.
- **M6 Limits.** On or off, by hand. Stock, cooldowns and "only while live" are left out until
  someone needs them: relay and PC would have to agree on them through every dropped connection.
- **M7 The list is on the PC,** by provider and payment id: Open or Done, plus Refunded or Disputed.
  A dispute after Done stays visible. Rows go 90 days after Done. Cloud mode has no PC to keep it,
  so the menu is hidden there in this version.
- **M8 What a viewer wrote for an Ask is private** (game ids, Discord names): on the PC only, never in
  the alert or in Recent tips. The alert shows the name, the item and the amount. That holds for any
  payment with a code that isn't a Sound's, matched or not. An item that changes kind gets a new code.
- **M9 Without Pro** the menu isn't shown and can't be edited. Open requests stay readable and can be
  finished. The tip page is as today. After 30 days the items go, like branding and goals; only the
  count of codes stays.
- **M10 Words.** "Menu", "Request", "Not available": never "Buy", "Order" or "Shop". The sheet says
  the streamer may say no. Terms: no raffles, bets, prizes or adult requests; the streamer fulfils,
  refunds and handles tax; under 18s need a parent. A word filter would catch honest titles and miss
  bad ones, so reports are handled by hand. A lawyer's look at this is advisable before launch.

## Screens
- **Tip page:** item cards under the goal. One tap opens a sheet: the item, its price, the line the
  streamer wrote ("Your game ID"), one button for each provider set up.
- **App, Tips:** a Menu tab (add, name, price, what to ask, on or off, order by dragging) and a
  Requests list with one button a row.

## Data
Relay migration: `tip_menu(install_id, items JSON, updated_at, lapsed_at)`. App database: `requests`. Both only
add tables. The live relay is migrated only with the owner's OK.

## Tests
Signed notices for both providers with and without a code; below, at and above the price; other
currency; zero and three digit currencies; the same notice twice and after a failed queue; a price
changed during checkout; an item switched off or deleted; full and partial refunds, before and after
Done; Pro ending with open requests; cloud mode; an Ask's message never in the alert payload or
Recent tips; hostile names, titles and messages.
