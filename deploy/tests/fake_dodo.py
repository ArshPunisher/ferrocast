"""A tiny fake Dodo Payments API for deploy/tests/dodo-keys.test.sh (stdlib only).

Accepts one test API key as a bearer token and serves GET /products?page_size=100 and
POST /products. SEED controls initial catalog state:
  empty (default)  only an unrelated foreign product
  existing         both Ferrocast Pro monthly ($13/Month) and yearly ($129/Year)
  partial          only Ferrocast Pro monthly
  wrong_price      Ferrocast Pro monthly at 500 cents instead of 1300
  wrong_currency   Ferrocast Pro monthly in EUR instead of USD
  one_cycle        Ferrocast Pro monthly whose term ends after one payment
  wrong_interval   Ferrocast Pro yearly billing Month instead of Year
  one_time         Ferrocast Pro monthly as one_time_price
  list_detail      list view returns integer price without interval; detail endpoint has it
  wrong_discount   Ferrocast Pro monthly has discount=50
  ppp_enabled      Ferrocast Pro monthly has purchasing_power_parity=True
  tax_inclusive    Ferrocast Pro monthly has tax_inclusive=True
  truncated        returns 100 items on every page (exceeds pagination limit)
FAIL_CREATE=1 causes POST /products to fail with 500. Prints the port it listens on, then serves.
"""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse

KEY = os.environ.get("DODO_TEST_KEY", "dodo_test_FakeKeyForTestsOnly000001")
SEED = os.environ.get("SEED", "empty")
FAIL_CREATE = os.environ.get("FAIL_CREATE") == "1"


def make_price(amount, interval, currency="USD", ptype="recurring_price", discount=0, ppp=False, tax_inclusive=False):
    return {
        "type": ptype,
        "currency": currency,
        "price": amount,
        "discount": discount,
        "purchasing_power_parity": ppp,
        "tax_inclusive": tax_inclusive,
        "payment_frequency_count": 1,
        "payment_frequency_interval": interval,
        "subscription_period_count": 10,
        "subscription_period_interval": "Year",
    }


products = [
    {
        "product_id": "pdt_ForeignProduct01",
        "name": "TransformX Pro",
        "tax_category": "saas",
        "price": make_price(2900, "Month"),
    }
]

if SEED in ("existing", "partial"):
    products.append(
        {
            "product_id": "pdt_ExistingMonthly01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month"),
        }
    )
if SEED == "existing":
    products.append(
        {
            "product_id": "pdt_ExistingYearly02",
            "name": "Ferrocast Pro yearly",
            "tax_category": "saas",
            "price": make_price(12900, "Year"),
        }
    )
elif SEED == "wrong_price":
    products.append(
        {
            "product_id": "pdt_WrongPrice01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(500, "Month"),
        }
    )
elif SEED == "wrong_currency":
    products.append(
        {
            "product_id": "pdt_WrongCurrency01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month", currency="EUR"),
        }
    )
elif SEED == "one_cycle":
    one = make_price(1300, "Month")
    one["subscription_period_count"] = 1
    one["subscription_period_interval"] = "Month"
    products.append(
        {
            "product_id": "pdt_OneCycle01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": one,
        }
    )
elif SEED == "wrong_interval":
    products.append(
        {
            "product_id": "pdt_WrongInterval01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month"),
        }
    )
    products.append(
        {
            "product_id": "pdt_WrongInterval02",
            "name": "Ferrocast Pro yearly",
            "tax_category": "saas",
            "price": make_price(12900, "Month"),
        }
    )
elif SEED == "one_time":
    products.append(
        {
            "product_id": "pdt_OneTime01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": {
                "type": "one_time_price",
                "currency": "USD",
                "price": 1300,
                "discount": 0,
                "purchasing_power_parity": False,
                "tax_inclusive": False,
            },
        }
    )
elif SEED == "list_detail":
    products.append(
        {
            "product_id": "pdt_DetailMonthly01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "currency": "USD",
            "price": 1300,
            "is_recurring": True,
            "price_detail": {
                "type": "recurring_price",
                "currency": "USD",
                "price": 1300,
            },
            "_full_price": make_price(1300, "Month"),
        }
    )
    products.append(
        {
            "product_id": "pdt_DetailYearly02",
            "name": "Ferrocast Pro yearly",
            "tax_category": "saas",
            "currency": "USD",
            "price": 12900,
            "is_recurring": True,
            "price_detail": {
                "type": "recurring_price",
                "currency": "USD",
                "price": 12900,
            },
            "_full_price": make_price(12900, "Year"),
        }
    )
elif SEED == "wrong_discount":
    products.append(
        {
            "product_id": "pdt_Discount01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month", discount=50),
        }
    )
elif SEED == "ppp_enabled":
    products.append(
        {
            "product_id": "pdt_Ppp01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month", ppp=True),
        }
    )
elif SEED == "tax_inclusive":
    products.append(
        {
            "product_id": "pdt_TaxInc01",
            "name": "Ferrocast Pro monthly",
            "tax_category": "saas",
            "price": make_price(1300, "Month", tax_inclusive=True),
        }
    )
elif SEED == "truncated":
    products.extend(
        {
            "product_id": "pdt_Other%03d" % i,
            "name": "Other Product %d" % i,
            "tax_category": "saas",
            "price": make_price(900, "Month"),
        }
        for i in range(99)
    )

created_seq = 0


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def authed(self):
        if self.headers.get("Authorization") != "Bearer " + KEY:
            self.reply(401, {"code": "UNAUTHORIZED", "message": "Invalid API key"})
            return False
        return True

    def do_GET(self):
        if not self.authed():
            return
        parsed = urlparse(self.path)
        if parsed.path.startswith("/products/"):
            pid = parsed.path[len("/products/"):]
            for p in products:
                if p.get("product_id") == pid:
                    detail = {
                        "product_id": p["product_id"],
                        "name": p["name"],
                        "tax_category": p.get("tax_category", "saas"),
                        "price": p.get("_full_price", p["price"]),
                    }
                    self.reply(200, detail)
                    return
            self.reply(404, {"code": "NOT_FOUND", "message": "Not found"})
            return
        if parsed.path != "/products":
            self.reply(404, {"code": "NOT_FOUND", "message": "Not found"})
            return
        qs = parse_qs(parsed.query)
        if qs.get("page_size") != ["100"]:
            self.reply(400, {"code": "BAD_REQUEST", "message": "expected page_size=100"})
            return
        listed = [{k: v for k, v in p.items() if k != "_full_price"} for p in products]
        self.reply(200, {"items": listed})

    def do_POST(self):
        global created_seq
        if not self.authed():
            return
        if self.path != "/products":
            self.reply(404, {"code": "NOT_FOUND", "message": "Not found"})
            return
        if FAIL_CREATE:
            self.reply(500, {"code": "INTERNAL_ERROR", "message": "create failed on purpose"})
            return
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0"))) or b"{}"
        body = json.loads(raw)
        pr = body.get("price") or {}
        valid = (
            body.get("tax_category") == "saas"
            and pr.get("type") == "recurring_price"
            and pr.get("currency") == "USD"
            and pr.get("discount") == 0
            and pr.get("purchasing_power_parity") is False
            and pr.get("tax_inclusive") is False
            and pr.get("payment_frequency_count") == 1
            and pr.get("subscription_period_count") == 10
            and pr.get("subscription_period_interval") == "Year"
            and (
                (body.get("name") == "Ferrocast Pro monthly" and pr.get("price") == 1300 and pr.get("payment_frequency_interval") == "Month")
                or (body.get("name") == "Ferrocast Pro yearly" and pr.get("price") == 12900 and pr.get("payment_frequency_interval") == "Year")
            )
        )
        if not valid:
            self.reply(422, {"code": "INVALID_PAYLOAD", "message": "unexpected product payload"})
            return
        created_seq += 1
        product = {
            "product_id": "pdt_Fake%06d" % created_seq,
            "name": body["name"],
            "tax_category": body["tax_category"],
            "price": pr,
        }
        products.append(product)
        self.reply(201, product)


server = HTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
sys.stdout.close()
server.serve_forever()
