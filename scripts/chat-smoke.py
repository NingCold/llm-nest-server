"""Exercise registration and chat over loopback with a disposable PostgreSQL database."""
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import uuid

from cloud_acceptance import Client


def smoke(binary, root, db):
    outbox = root / "outbox"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"
    origin = "http://" + addr
    env = {**os.environ, "CLOUD_DATABASE_URL": db, "CLOUD_BIND": addr, "CLOUD_PUBLIC_URL": origin,
           "CLOUD_MAIL_OUTBOX": str(outbox),
           "CLOUD_ATTACHMENTS_DIR": str(root / "attachments"), "CLOUD_REQUIRE_ENCRYPTION": "false"}
    process = subprocess.Popen([binary], env=env)
    try:
        clients = [Client(origin, None) for _ in range(2)]
        for attempt in range(150):
            if process.poll() is not None:
                raise RuntimeError(f"Server exited on startup: {process.returncode}")
            try:
                assert clients[0].request("/health") == b"ok"
                break
            except urllib.error.URLError:
                if attempt == 149:
                    raise
                time.sleep(0.2)
        assert b"/account.js" in clients[0].request("/")
        clients[0].request("/chat", status=404)
        clients[0].request("/assets/unknown.js", status=404)
        clients[0].request("/api/auth/verify-email", method="GET", status=405)
        ids = []
        for client in clients:
            email = f"chat-{uuid.uuid4().hex}@example.invalid"
            invite = subprocess.check_output([binary, "invite"], env=env, text=True).strip()
            password = secrets.token_urlsafe(24)
            pending = client.request("/api/auth/register", "POST", {"invite": invite, "email": email,
                           "password": password, "name": "Chat smoke"})
            def emailed_link(recipient, subject):
                for p in outbox.glob("*.json"):
                    letter = json.loads(p.read_text(encoding="utf-8"))
                    if letter["to"] == recipient and letter["subject"] == subject:
                        return letter["body"].split("：", 1)[1]
                raise AssertionError(f"missing {subject}")

            if not ids:
                client.request("/api/auth/resend", "POST", pending)
                email = f"corrected-{uuid.uuid4().hex}@example.invalid"
                client.request("/api/auth/registration", "PATCH", {**pending, "email": email})
            verify = emailed_link(email, "验证邮箱")
            assert verify.startswith(origin + "/#/verify?token=")
            token = re.fullmatch(r".*token=([a-f0-9]+)", verify)[1]
            # A mail reader can fetch the URL without confirming it.
            assert b"/account.js" in client.request(verify.removeprefix(origin))
            if not ids:
                client.request("/api/auth/verify-email", "POST", {"token": token}, status=204)
                client.request("/api/me", status=401)
                client.request("/api/auth/verify-email", "POST", {"token": token}, status=400)
                first_login = client.request("/api/auth/login", "POST", {"email": email, "password": password})
                client.request("/api/auth/forgot", "POST", {"email": email})
                reset = emailed_link(email, "重设密码")
                assert reset.startswith(origin + "/#/reset?token=")
                assert b"/account.js" in client.request(reset.removeprefix(origin))
                new_password = secrets.token_urlsafe(24)
                client.request("/api/auth/reset", "POST", {"token": reset.split("token=",1)[1], "password": new_password})
                client.request("/api/me", status=401)
                result = client.request("/api/auth/login", "POST", {"email": email, "password": new_password})
                assert result["account"]["id"] == first_login["account"]["id"]
                ids.append(result["account"]["id"])
            else:
                ids.append(client.request("/api/auth/verify", "POST", {"token": token})["account"]["id"])
        first, second = clients
        chat = first.request("/api/chat/direct", "POST", {"accountId": ids[1]})["id"]
        assert second.request("/api/chat/direct", "POST", {"accountId": ids[0]})["id"] == chat
        path = f"/api/chat/conversations/{chat}/messages"
        message = {"requestId": str(uuid.uuid4()), "text": "Hello from chat smoke"}
        sent = first.request(path, "POST", message)["id"]
        assert first.request(path, "POST", message)["id"] == sent
        assert [row["id"] for row in second.request(path)["messages"]] == [sent]
        print("PASS: standalone server, account page, invite/resend/correct/verify, reset and session revocation, two registrations, shared direct chat, send/retry and delivery")
    finally:
        if process.poll() is None:
            process.terminate()
        process.wait(timeout=10)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        smoke(Path(sys.argv[1]).resolve(), Path(tmp), os.environ["CLOUD_TEST_DATABASE_URL"])
