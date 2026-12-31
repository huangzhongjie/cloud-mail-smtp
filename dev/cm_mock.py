#!/usr/bin/env python3
"""贴近当前 maillab/cloud-mail 接口语义的本地联调 mock。"""
import json
import os
import re
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

LOCK = threading.Lock()

STATE = {
    "accounts": [
        {"accountId": 1, "email": "admin@example.com", "name": "admin", "userId": 1, "allReceive": 1, "sort": 10, "isDel": 0},
        {"accountId": 2, "email": "alias@example.com", "name": "alias", "userId": 1, "allReceive": 1, "sort": 5, "isDel": 0},
    ],
    "emails": [
        {
            "emailId": 1, "sendEmail": "alice@ext.com", "name": "Alice", "toEmail": "admin@example.com",
            "toName": "admin", "accountId": 1, "userId": 1, "subject": "Hello from Alice",
            "text": "hi there", "content": "<div>hi there</div>", "type": 0, "status": 2,
            "unread": 0, "isDel": 0, "folderId": 0, "isStar": 0, "createTime": "2026-12-20 10:00:00",
            "messageId": "<msg1@ext.com>", "inReplyTo": "", "relation": "", "cc": "[]", "bcc": "[]",
            "attList": [],
        },
        {
            "emailId": 2, "sendEmail": "bob@ext.com", "name": "Bob", "toEmail": "admin@example.com",
            "toName": "admin", "accountId": 1, "userId": 1, "subject": "Report attached",
            "text": "see attached", "content": "<div>see attached</div>", "type": 0, "status": 2,
            "unread": 0, "isDel": 0, "folderId": 0, "isStar": 0, "createTime": "2026-12-21 11:30:00",
            "messageId": "<msg2@ext.com>", "inReplyTo": "<msg1@ext.com>", "relation": "",
            "cc": json.dumps([{"address": "cc@ext.com", "name": ""}]), "bcc": "[]",
            "attList": [
                {"attId": 21, "emailId": 2, "userId": 1, "accountId": 1, "key": "attachments/report.txt",
                 "filename": "report.txt", "mimeType": "text/plain", "size": 12, "type": 0, "status": 1}
            ],
        },
        {
            "emailId": 3, "sendEmail": "admin@example.com", "name": "admin", "toEmail": "",
            "toName": "", "accountId": 1, "userId": 1, "subject": "Sent mail",
            "text": "sent body", "content": "<div>sent body</div>", "type": 1, "status": 1,
            "unread": 1, "isDel": 0, "folderId": 0, "isStar": 0, "createTime": "2026-12-22 09:15:00",
            "messageId": "<sent3@example.com>", "inReplyTo": "", "relation": "",
            "recipient": json.dumps([{"address": "carol@ext.com", "name": ""}]),
            "cc": "[]", "bcc": "[]", "attList": [],
        },
        {
            "emailId": 4, "sendEmail": "dave@ext.com", "name": "Dave", "toEmail": "alias@example.com",
            "toName": "alias", "accountId": 2, "userId": 1, "subject": "Alias mail",
            "text": "alias body", "content": "<div>alias body</div>", "type": 0, "status": 2,
            "unread": 0, "isDel": 0, "folderId": 0, "isStar": 0, "createTime": "2026-12-23 08:00:00",
            "messageId": "<msg4@ext.com>", "inReplyTo": "", "relation": "",
            "cc": "[]", "bcc": "[]", "attList": [],
        },
    ],
    "folders": [],
    "atts": {"attachments/report.txt": b"report body\n"},
    "stars": {3},
    "sent": [],
    "deleted": [],
    "trash_deleted": [],
    "restored": [],
    "moves": [],
    "folder_calls": [],
    "next_id": 100,
    "next_folder_id": 10,
}


def ok(data=None):
    return {"code": 200, "message": "success", "data": data}


def fail(message):
    return {"code": 400, "message": message, "data": None}


def public_email(e):
    out = dict(e)
    out["isStar"] = 1 if e["emailId"] in STATE["stars"] else 0
    return out


def summary_email(e):
    """emailListColumns：只返回摘要，不再支持 full=1 返回正文。"""
    item = public_email(e)
    for k in ("attList", "messageId", "inReplyTo", "relation", "content", "text"):
        item.pop(k, None)
    raw_text = e.get("text") or re.sub(r"<[^>]+>", " ", e.get("content") or "")
    item["summary"] = re.sub(r"\s+", " ", raw_text).strip()[:120]
    return item


def parse_ids(v):
    if isinstance(v, list):
        return [int(x) for x in v]
    return [int(x) for x in str(v or "").split(",") if x.strip()]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        if os.environ.get("CM_MOCK_LOG") == "1":
            print(fmt % args, flush=True)

    def _json(self, obj, status=200):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _read_body(self):
        n = int(self.headers.get("Content-Length", "0") or 0)
        raw = self.rfile.read(n) if n else b""
        try:
            return json.loads(raw) if raw else {}
        except Exception:
            return {}

    def _auth_ok(self):
        if self.headers.get("Authorization", "") != "mock-jwt-token":
            self._json({"code": 401, "message": "未登录", "data": None})
            return False
        return True

    def do_GET(self):
        u = urlparse(self.path)
        q = {k: v[0] for k, v in parse_qs(u.query).items()}
        if u.path == "/__state":
            return self._json({
                "sent": STATE["sent"],
                "deleted": STATE["deleted"],
                "trash_deleted": STATE["trash_deleted"],
                "restored": STATE["restored"],
                "moves": STATE["moves"],
                "folder_calls": STATE["folder_calls"],
                "emails": [public_email(e) for e in STATE["emails"]],
                "folders": STATE["folders"],
                "stars": sorted(STATE["stars"]),
            })
        if u.path == "/api/setting/websiteConfig":
            return self._json(ok({"r2Domain": "", "title": "mock"}))
        if u.path.startswith("/attachments/"):
            key = u.path.lstrip("/")
            data = STATE["atts"].get(key)
            if data is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if not self._auth_ok():
            return
        with LOCK:
            if u.path == "/api/account/list":
                return self._json(ok(STATE["accounts"]))
            if u.path == "/api/folder/list":
                rows = sorted(STATE["folders"], key=lambda f: (f.get("sort", 0), f["folderId"]))
                return self._json(ok([{"folderId": f["folderId"], "name": f["name"]} for f in rows]))
            if u.path == "/api/email/message":
                eid = int(q.get("emailId", "0") or 0)
                item = next((e for e in STATE["emails"] if e["emailId"] == eid and e["isDel"] in (0, 2)), None)
                if item is None:
                    return self._json(fail("邮件不存在"))
                return self._json(ok(public_email(item)))
            if u.path == "/api/star/list":
                cursor = int(q.get("emailId", "0") or 0)
                size = max(1, min(int(q.get("size", "50") or 50), 50))
                rows = [e for e in STATE["emails"] if e["isDel"] == 0 and e["emailId"] in STATE["stars"]]
                text = q.get("text", "").strip().lower()
                if text:
                    rows = [e for e in rows if text in (e.get("subject") or "").lower()]
                if cursor > 0:
                    rows = [e for e in rows if e["emailId"] < cursor]
                rows.sort(key=lambda e: e["emailId"], reverse=True)
                rows = rows[:size]
                items = []
                for e in rows:
                    it = public_email(e)
                    it["isStar"] = 1
                    items.append(it)
                # 与上游一致：星标列表不返回 total
                return self._json(ok({"list": items}))
            if u.path == "/api/email/list":
                is_trash = q.get("folder") == "trash"
                folder_id = int(q.get("folderId", "0") or 0)
                kind = int(q.get("type", "0"))
                cursor = int(q.get("emailId", "0") or 0)
                cursor_time = q.get("createTime", "")
                asc = q.get("timeSort", "0") == "1"
                size = max(1, min(int(q.get("size", "50") or 50), 50))
                all_receive = q.get("allReceive", "1") == "1"
                account_id = int(q.get("accountId", "0") or 0)

                if is_trash:
                    rows = [e for e in STATE["emails"] if e["isDel"] == 2]
                elif folder_id > 0:
                    rows = [e for e in STATE["emails"] if e["isDel"] == 0 and e.get("folderId", 0) == folder_id]
                else:
                    rows = [
                        e for e in STATE["emails"]
                        if e["type"] == kind and e["isDel"] == 0 and e.get("folderId", 0) == 0
                        and (all_receive or e["accountId"] == account_id)
                    ]

                text = q.get("text", "").strip().lower()
                if text:
                    rows = [e for e in rows if text in (e.get("subject") or "").lower()]
                start_date = q.get("startDate", "")
                end_date = q.get("endDate", "")
                if start_date:
                    rows = [e for e in rows if e["createTime"] >= start_date]
                if end_date:
                    rows = [e for e in rows if e["createTime"] <= end_date]

                total = len(rows)
                has_cursor = False
                if is_trash:
                    if cursor and cursor_time:
                        rows = [e for e in rows if (e["createTime"], e["emailId"]) < (cursor_time, cursor)]
                        has_cursor = True
                    rows.sort(key=lambda e: (e["createTime"], e["emailId"]), reverse=True)
                else:
                    if cursor:
                        rows = [e for e in rows if (e["emailId"] > cursor if asc else e["emailId"] < cursor)]
                        has_cursor = True
                    rows.sort(key=lambda e: e["emailId"], reverse=not asc)

                rows = rows[:size]
                payload = {"list": [summary_email(e) for e in rows]}
                # 当前上游：只有首页返回 total，后续游标页只返回 list。
                if not has_cursor:
                    payload["total"] = total
                return self._json(ok(payload))

            if u.path == "/api/email/latest":
                cursor = int(q.get("emailId", "0") or 0)
                all_receive = q.get("allReceive", "1") == "1"
                account_id = int(q.get("accountId", "0") or 0)
                rows = [
                    summary_email(e) for e in STATE["emails"]
                    if e["type"] == 0 and e["isDel"] == 0 and e.get("folderId", 0) == 0
                    and e["emailId"] > cursor and (all_receive or e["accountId"] == account_id)
                ]
                rows.sort(key=lambda e: e["emailId"], reverse=True)
                return self._json(ok(rows[:50]))

        self._json({"code": 404, "message": "not found", "data": None})

    def do_POST(self):
        u = urlparse(self.path)
        body = self._read_body()
        if u.path == "/__set_star":
            # 测试辅助：直接改服务端星标集合，模拟用户在网页端操作，不经过桥接 /star/add
            eid = int(body.get("emailId", 0))
            if body.get("star"):
                STATE["stars"].add(eid)
            else:
                STATE["stars"].discard(eid)
            return self._json(ok({"stars": sorted(STATE["stars"])}))
        if u.path == "/__push":
            with LOCK:
                STATE["next_id"] += 1
                eid = STATE["next_id"]
                STATE["emails"].append({
                    "emailId": eid, "sendEmail": "ext@example.com", "name": "ext", "toEmail": "",
                    "toName": "", "accountId": body.get("accountId", 1), "userId": 1,
                    "subject": body.get("subject", "mock push"), "text": "pushed body",
                    "content": "<p>pushed body</p>",
                    "recipient": json.dumps([{"address": "admin@example.com", "name": ""}]),
                    "cc": "", "bcc": "", "messageId": f"<push{eid}@example.com>",
                    "inReplyTo": "", "relation": "", "type": 0, "status": 0, "unread": 0,
                    "isDel": 0, "folderId": 0, "createTime": "2026-12-24 00:00:00", "attList": [],
                })
            return self._json(ok({"emailId": eid}))
        if u.path == "/__seed_trash":
            count = int(body.get("count", 120))
            with LOCK:
                ids = []
                for i in range(count):
                    STATE["next_id"] += 1
                    eid = STATE["next_id"]
                    ids.append(eid)
                    STATE["emails"].append({
                        "emailId": eid, "sendEmail": "trash@ext.com", "name": "Trash",
                        "toEmail": "admin@example.com", "toName": "", "accountId": 1, "userId": 1,
                        "subject": f"Trash seed {eid}", "text": f"trash body {eid}",
                        "content": f"<p>trash body {eid}</p>", "cc": "[]", "bcc": "[]",
                        "recipient": "[]", "messageId": f"<trash{eid}@example.com>",
                        "inReplyTo": "", "relation": "", "type": i % 2, "status": 1,
                        "unread": i % 2, "isDel": 2, "folderId": 0,
                        "createTime": "2026-12-25 00:00:00", "attList": [],
                    })
            return self._json(ok(ids))
        if u.path == "/api/login":
            login_users = {"admin@example.com", "alias@example.com", "extra@example.com"}
            if body.get("email") in login_users and body.get("password") == "secret":
                return self._json(ok({"token": "mock-jwt-token"}))
            return self._json({"code": 400, "message": "账号或密码错误", "data": None})
        if not self._auth_ok():
            return
        with LOCK:
            if u.path == "/api/folder/add":
                name = (body.get("name") or "").strip()
                if not name or len(name) > 50:
                    return self._json(fail("name invalid"))
                if any(f["name"].lower() == name.lower() for f in STATE["folders"]):
                    return self._json(fail("文件夹名称已存在"))
                fid = STATE["next_folder_id"]
                STATE["next_folder_id"] += 1
                STATE["folders"].append({"folderId": fid, "name": name, "sort": fid, "userId": 1})
                STATE["folder_calls"].append(["add", name])
                return self._json(ok(fid))
            if u.path == "/api/email/send":
                STATE["sent"].append(body)
                STATE["next_id"] += 1
                eid = STATE["next_id"]
                rec = {
                    "emailId": eid,
                    "sendEmail": next((a["email"] for a in STATE["accounts"] if a["accountId"] == body.get("accountId")), "admin@example.com"),
                    "name": body.get("name", ""), "toEmail": "", "toName": "",
                    "accountId": body.get("accountId", 1), "userId": 1, "subject": body.get("subject", ""),
                    "text": body.get("text", ""), "content": body.get("content", ""),
                    "recipient": json.dumps([{"address": a, "name": ""} for a in body.get("receiveEmail", [])]),
                    "cc": json.dumps([{"address": a, "name": ""} for a in body.get("ccEmail", [])]),
                    "bcc": json.dumps([{"address": a, "name": ""} for a in body.get("bccEmail", [])]),
                    "messageId": f"<sent{eid}@example.com>", "inReplyTo": "", "relation": "",
                    "type": 1, "status": 1, "unread": 1, "isDel": 0, "folderId": 0,
                    "createTime": "2026-12-24 00:00:00", "attList": [],
                }
                STATE["emails"].append(rec)
                return self._json(ok([rec]))
            if u.path == "/api/star/add":
                eid = int(body.get("emailId", 0))
                STATE["stars"].add(eid)
                return self._json(ok())
        self._json({"code": 404, "message": "not found", "data": None})

    def do_PUT(self):
        u = urlparse(self.path)
        body = self._read_body()
        if not self._auth_ok():
            return
        with LOCK:
            if u.path == "/api/folder/update":
                fid = int(body.get("folderId", 0))
                name = (body.get("name") or "").strip()
                folder = next((f for f in STATE["folders"] if f["folderId"] == fid), None)
                if folder is None or not name or len(name) > 50:
                    return self._json(fail("文件夹不存在或名称非法"))
                if any(f["folderId"] != fid and f["name"].lower() == name.lower() for f in STATE["folders"]):
                    return self._json(fail("文件夹名称已存在"))
                folder["name"] = name
                STATE["folder_calls"].append(["update", fid, name])
                return self._json(ok())
            if u.path == "/api/email/move":
                ids = parse_ids(body.get("emailIds", []))
                fid = int(body.get("folderId", 0))
                if len(ids) > 95:
                    return self._json(fail("单次最多移动 95 封"))
                if fid != 0 and not any(f["folderId"] == fid for f in STATE["folders"]):
                    return self._json(fail("目标文件夹不存在"))
                moved = []
                for e in STATE["emails"]:
                    if e["emailId"] in ids and e["isDel"] == 0:
                        e["folderId"] = fid
                        moved.append(e["emailId"])
                STATE["moves"].append({"emailIds": ids, "folderId": fid, "moved": moved})
                if ids and not moved:
                    return self._json(fail("没有可移动的邮件"))
                return self._json(ok(moved))
            if u.path == "/api/email/restore":
                ids = parse_ids(body.get("emailIds", []))
                for e in STATE["emails"]:
                    if e["emailId"] in ids and e["isDel"] == 2:
                        e["isDel"] = 0
                        e.pop("trashTime", None)
                STATE["restored"].append(ids)
                return self._json(ok())
            if u.path == "/api/email/read":
                ids = parse_ids(body.get("emailIds", []))
                unread = int(body.get("unread", 1))
                for e in STATE["emails"]:
                    if e["emailId"] in ids and e["type"] == 0:
                        e["unread"] = unread
                return self._json(ok())
        self._json({"code": 404, "message": "not found", "data": None})

    def do_DELETE(self):
        u = urlparse(self.path)
        q = {k: v[0] for k, v in parse_qs(u.query).items()}
        if not self._auth_ok():
            return
        with LOCK:
            if u.path == "/api/email/delete":
                ids = parse_ids(q.get("emailIds", ""))
                STATE["deleted"].append(ids)
                for e in STATE["emails"]:
                    if e["emailId"] in ids and e["isDel"] == 0:
                        e["isDel"] = 2
                        e["trashTime"] = "2026-12-26 12:00:00"
                return self._json(ok())
            if u.path == "/api/email/trashDelete":
                ids = parse_ids(q.get("emailIds", ""))
                STATE["trash_deleted"].append(ids)
                STATE["emails"] = [e for e in STATE["emails"] if not (e["emailId"] in ids and e["isDel"] == 2)]
                return self._json(ok())
            if u.path == "/api/folder/delete":
                fid = int(q.get("folderId", "0") or 0)
                STATE["folder_calls"].append(["delete", fid])
                for e in STATE["emails"]:
                    if e.get("folderId", 0) == fid:
                        e["folderId"] = 0
                STATE["folders"] = [f for f in STATE["folders"] if f["folderId"] != fid]
                return self._json(ok())
            if u.path == "/api/star/cancel":
                eid = int(q.get("emailId", "0"))
                STATE["stars"].discard(eid)
                return self._json(ok())
        self._json({"code": 404, "message": "not found", "data": None})


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8899
    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"mock cloud-mail listening on 127.0.0.1:{port}", flush=True)
    srv.serve_forever()
