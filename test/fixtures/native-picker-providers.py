"""Synthetic provider catalogs for the offscreen desktop checks."""
import base64
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import sys
from urllib.parse import parse_qs, urlsplit


def serve_codex():
    model = {
        "id": "model-a", "model": "model-a", "displayName": "Research model",
        "description": "Sample model for UI verification", "isDefault": True,
        "supportedReasoningEfforts": [
            {"effort": effort, "description": ""} for effort in ("low", "medium", "high")
        ],
        "defaultReasoningEffort": "medium",
    }
    results = {"initialize": {}, "model/list": {"data": [model], "nextCursor": None}}
    for line in sys.stdin:
        request = json.loads(line)
        if isinstance(request.get("id"), int) and request.get("method") in results:
            print(json.dumps({"id": request["id"], "result": results[request["method"]]}), flush=True)


def serve_opencode():
    username = os.environ["OPENCODE_SERVER_USERNAME"]
    password = os.environ["OPENCODE_SERVER_PASSWORD"]
    assert username == "opencode" and password
    authorization = "Basic " + base64.b64encode(f"{username}:{password}".encode()).decode()
    catalogs = {
        "/api/plugin": [{"id": "opencode"}],
        "/api/model": [{
            "providerID": "opencode", "id": "research", "name": "Research model",
            "variants": [{"id": "low"}, {"id": "high"}],
        }],
    }

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            url = urlsplit(self.path)
            if url.path not in catalogs or not parse_qs(url.query).get("location[directory]"):
                self.send_error(404)
            elif self.headers.get("Authorization") != authorization:
                self.send_error(401)
            else:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps({"data": catalogs[url.path]}).encode())

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        print(f"server listening on http://127.0.0.1:{server.server_port}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        sys.exit("The model catalog fixture requires a GitHub-hosted runner.")
    provider, command, *_ = sys.argv[1:]
    if (provider, command) == ("codex", "app-server"):
        serve_codex()
    elif (provider, command) == ("opencode", "serve"):
        serve_opencode()
    else:
        sys.exit("Unsupported synthetic provider command.")
