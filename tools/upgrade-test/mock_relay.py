"""A tiny local stand-in for the Ferrocast relay, only for the tips-settings paths:
  POST   /v1/installs       -> a made-up install id and secret
  PUT    /v1/tips/config    -> the settings as the relay would clean them (secrets become has_secret)
  DELETE /v1/tips/config    -> 204
  GET    /v1/link           -> a WebSocket that stays open and is ignored (the engine's relay link)
Everything else is 404 and is remembered in `.unexpected`. `.seen` lists every call.
"""
import base64, hashlib, json, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'

class MockRelay:
    def __init__(self):
        self.seen, self.unexpected = [], []
        relay = self
        class H(BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'
            def log_message(self, *a): pass
            def _send(self, code, body=None):
                data = json.dumps(body).encode() if body is not None else b''
                self.send_response(code)
                self.send_header('content-type', 'application/json'); self.send_header('content-length', str(len(data)))
                self.end_headers(); self.wfile.write(data)
            def _body(self):
                n = int(self.headers.get('content-length') or 0)
                return json.loads(self.rfile.read(n) or b'null') if n else None
            def _route(self):
                relay.seen.append(f'{self.command} {self.path}')
                p = self.path.split('?')[0]
                if self.command == 'POST' and p == '/v1/installs':
                    return self._send(200, {'install_id': 'mock-install-0001', 'install_secret': 'mock-secret-0001'})
                if self.command == 'PUT' and p == '/v1/tips/config':
                    cfg = self._body() or {}
                    out = {k: cfg.get(k, '') for k in ('handle', 'display_name', 'message')}
                    for prov in ('razorpay', 'kofi', 'stripe'):
                        c = cfg.get(prov)
                        out[prov] = None if not c else {'page_url': c.get('page_url', ''), 'page_id': c.get('page_id'),
                                                        'test_mode': bool(c.get('test_mode')), 'has_secret': bool(c.get('secret'))}
                    base = f'http://127.0.0.1:{relay.port}'
                    h = out['handle'] or 'mock'
                    return self._send(200, {'config': out, 'page_url': f'{base}/t/{h}',
                                            'webhooks': {k: f'{base}/hooks/{k}/{h}' for k in ('razorpay', 'kofi', 'stripe')}})
                if self.command == 'DELETE' and p == '/v1/tips/config':
                    return self._send(204)
                if p == '/v1/link' and 'upgrade' in (self.headers.get('connection') or '').lower():
                    key = self.headers['sec-websocket-key']
                    acc = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
                    self.send_response(101); self.send_header('upgrade', 'websocket'); self.send_header('connection', 'Upgrade')
                    self.send_header('sec-websocket-accept', acc); self.end_headers()
                    self.wfile.flush()
                    try:
                        while self.connection.recv(4096): pass
                    except OSError: pass
                    self.close_connection = True
                    return
                relay.unexpected.append(f'{self.command} {self.path}')
                self._send(404, {'error': {'code': 'not_found', 'message': 'mock relay: not implemented'}})
            do_GET = do_POST = do_PUT = do_DELETE = _route
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), H)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        self.url = f'http://127.0.0.1:{self.port}'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown(); self.server.server_close()
