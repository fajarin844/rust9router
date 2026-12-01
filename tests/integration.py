#!/usr/bin/env python3
"""Offline end-to-end smoke tests; uses only the Python standard library."""
import http.client
import http.server
import json
import os
import pathlib
import socket
import subprocess
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
calls = []

class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        calls.append((self.path, payload, self.headers.get('Authorization')))
        if self.path.startswith('/fail/'):
            self.send_response(429); self.end_headers(); self.wfile.write(b'limited'); return
        if payload.get('stream'):
            self.send_response(200); self.send_header('Content-Type', 'text/event-stream'); self.end_headers()
            self.wfile.write(b'data: {"hello":true}\n\ndata: [DONE]\n\n'); self.wfile.flush(); return
        response = json.dumps({'model': payload['model'], 'messages': payload.get('messages')}).encode()
        self.send_response(200); self.send_header('Content-Type', 'application/json'); self.send_header('Content-Length', str(len(response))); self.end_headers(); self.wfile.write(response)

def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0)); return sock.getsockname()[1]

def request(port, method, path, payload=None, key='secret'):
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
    headers = {'Authorization': 'Bearer ' + key} if key else {}
    if payload is not None: headers['Content-Type'] = 'application/json'
    conn.request(method, path, body=payload, headers=headers)
    response = conn.getresponse(); status, content_type, body = response.status, response.getheader('Content-Type'), response.read(); conn.close()
    return status, content_type, body

def main():
    subprocess.run(['cargo', 'build', '--quiet'], cwd=ROOT, check=True)
    provider = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Provider)
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    pport, port = provider.server_port, free_port()
    with tempfile.TemporaryDirectory() as temp:
        config = pathlib.Path(temp) / 'routes.conf'
        config.write_text(f'assistant | http://127.0.0.1:{pport}/fail | broken | TEST_PROVIDER_KEY\nassistant | http://127.0.0.1:{pport}/ok | real-model | TEST_PROVIDER_KEY\n')
        env = {**os.environ, 'PORT': str(port), 'HOST': '127.0.0.1', 'ROUTER_CONFIG': str(config), 'ROUTER_API_KEY': 'secret', 'TEST_PROVIDER_KEY': 'provider-secret', 'NO_PROXY': '127.0.0.1,localhost'}
        process = subprocess.Popen([str(ROOT / 'target/debug/rust9router')], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            for _ in range(100):
                try:
                    if request(port, 'GET', '/health', key=None)[0] == 200: break
                except OSError: time.sleep(.05)
            else: raise AssertionError('server did not start')
            assert request(port, 'GET', '/dashboard', key=None)[0] == 200
            assert request(port, 'GET', '/v1/models', key=None)[0] == 401
            status, _, data = request(port, 'GET', '/v1/models'); assert status == 200 and json.loads(data)['data'][0]['id'] == 'assistant'
            payload = json.dumps({'model': 'assistant', 'messages': [{'role': 'user', 'content': 'hello\nworld "escaped"'}]})
            status, _, data = request(port, 'POST', '/v1/chat/completions', payload)
            assert status == 200, (status, data)
            result = json.loads(data); assert result['model'] == 'real-model' and result['messages'][0]['content'] == 'hello\nworld "escaped"'
            assert [c[0] for c in calls] == ['/fail/chat/completions', '/ok/chat/completions']
            assert all(c[2] == 'Bearer provider-secret' for c in calls)
            status, content_type, data = request(port, 'POST', '/v1/chat/completions', json.dumps({'model':'assistant','messages':[], 'stream':True}))
            assert status == 200 and content_type == 'text/event-stream' and b'data: [DONE]' in data
            assert request(port, 'POST', '/v1/chat/completions', '{"model":"missing"}')[0] == 404
            assert request(port, 'POST', '/v1/chat/completions', '{"model":"assistant",}')[0] == 400
            status, _, data = request(port, 'GET', '/api/status'); stats = json.loads(data)
            assert status == 200 and stats['requests'] == 2 and stats['routes'][0]['providers'] == 2
            assert b'provider-secret' not in data
            print('Integration tests passed')
        finally:
            process.terminate(); process.wait(timeout=5); provider.shutdown()

if __name__ == '__main__': main()
