#!/usr/bin/env python3
"""Check the deployed bridge without printing credentials or private messages."""
import argparse
import json
import sys
import urllib.error
import urllib.request
from pathlib import Path


def call(url, token, name, arguments):
    payload = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}}
    request = urllib.request.Request(url, json.dumps(payload).encode(), headers={
        "Authorization": "Bearer " + token, "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream"})
    with urllib.request.urlopen(request, timeout=15) as response:
        raw = response.read(4 * 1024 * 1024 + 1)
        if len(raw) > 4 * 1024 * 1024:
            raise ValueError("Bridge response exceeds 4 MiB")
        text = raw.decode()
        if response.headers.get_content_type() == "text/event-stream":
            events = [line[5:].strip() for line in text.splitlines()
                      if line.startswith("data:")]
            replies = [json.loads(event) for event in events]
            reply = next(value for value in replies if value.get("id") == 1)
        else:
            reply = json.loads(text)
    if "error" in reply:
        raise ValueError("Bridge returned a JSON-RPC error")
    result = reply["result"]
    if result.get("isError"):
        raise ValueError("Bridge tool failed")
    if "structuredContent" in result:
        return result["structuredContent"]
    return json.loads(next(item["text"] for item in result["content"]
                           if item["type"] == "text"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:4320/whatsapp/mcp")
    parser.add_argument("--key-file", type=Path, required=True)
    parser.add_argument("--legacy-paths", action="store_true", help="Use a bridge without --executor-paths")
    args = parser.parse_args()
    prefix = "" if args.legacy_paths else "queries."
    # Keep the credential on this Mac and prohibit redirects to other destinations.
    from urllib.parse import urlparse
    parsed = urlparse(args.url)
    if parsed.scheme != "http" or parsed.hostname != "127.0.0.1":
        parser.error("--url must use http://127.0.0.1")
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            raise ValueError("Bridge redirect refused")
    urllib.request.install_opener(urllib.request.build_opener(
        urllib.request.ProxyHandler({}), NoRedirect()))
    token = args.key_file.read_text().strip()
    if not token:
        raise ValueError("Empty bridge key")
    status = call(args.url, token, prefix + "whatsapp_status", {})
    if status.get("accessible") is not True or status.get("schema_error"):
        print("FAIL: background bridge cannot read the WhatsApp database. "
              "Check the installed helper's macOS privacy grant and signing identity.")
        return 1
    chats = call(args.url, token, prefix + "find_chats", {"limit": 1})
    if chats.get("error"):
        raise ValueError("Chat query failed")
    if chats.get("chats"):
        messages = call(args.url, token, prefix + "read_messages",
                        {"chat_id": chats["chats"][0]["id"], "limit": 1})
        if messages.get("error"):
            raise ValueError("Message query failed")
    print("PASS: background bridge database access, schema, and read queries.")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, StopIteration):
        print("FAIL: bridge unavailable or returned an invalid response.", file=sys.stderr)
        sys.exit(1)
