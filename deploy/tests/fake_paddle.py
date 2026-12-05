"""A tiny fake Paddle Billing API for deploy/tests/paddle-keys.test.sh (stdlib only).

Accepts one sandbox API key as a bearer token and serves Ferrocast Pro's two prices
(GET /prices/{id}). WRONG_AMOUNT=1 makes the monthly price cost the wrong amount;
OTHER_PRODUCT=1 puts the prices on another product. Prints the port it listens on, then serves.
"""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

KEY = "pdl_sdbx_apikey_FakeKeyForTestsOnly000001"
PRODUCT = "pro_01fakeproduct00000000001"
PRICES = {
    "pri_01fakemonthly0000000001": ("month", "1300"),
    "pri_01fakeyearly00000000002": ("year", "12900"),
}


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

    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer " + KEY or self.headers.get("Paddle-Version") != "1":
            self.reply(403, {"error": {"code": "forbidden", "detail": "invalid key"}})
            return
        pid = self.path.rsplit("/", 1)[-1]
        if not self.path.startswith("/prices/") or pid not in PRICES:
            self.reply(404, {"error": {"code": "not_found", "detail": "no such price"}})
            return
        interval, amount = PRICES[pid]
        if os.environ.get("WRONG_AMOUNT") == "1" and interval == "month":
            amount = "500"
        product = "pro_01otherproduct0000000009" if os.environ.get("OTHER_PRODUCT") == "1" else PRODUCT
        self.reply(
            200,
            {
                "data": {
                    "id": pid,
                    "product_id": product,
                    "status": "active",
                    "billing_cycle": {"interval": interval, "frequency": 1},
                    "unit_price": {"amount": amount, "currency_code": "USD"},
                }
            },
        )


server = HTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
sys.stdout.close()
server.serve_forever()
