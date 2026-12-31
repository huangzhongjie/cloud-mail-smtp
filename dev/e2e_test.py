#!/usr/bin/env python3
"""cloud-mail-smtp 端到端联调脚本（需要先启动 dev/cm_mock.py 与 cloud-mail-smtp）。

登录语义：
  用户名 = cloud-mail 账号邮箱（密码 = cloud-mail 密码）
    - `admin@example.com`   多邮箱：INBOX/Sent 聚合 + 每个邮箱一个文件夹
    - `admin@example.com*`  单邮箱：只暴露该邮箱的 INBOX/Sent
"""
import base64
import json
import re
import socket
import ssl
import sys
import time
import urllib.request

MOCK = "http://127.0.0.1:8899"
IMAP_PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 1143
SMTP_PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 1250
USE_TLS = "--tls" in sys.argv
IMAP_TLS_PORT = 1993
SMTP_TLS_PORT = 1465
SUBMISSION_PORT = 1587

USER = "admin@example.com"
PASSWORD = "secret"

FAILED = []


def check(cond, msg):
    if cond:
        print(f"  ok  - {msg}")
    else:
        print(f" FAIL - {msg}")
        FAILED.append(msg)


class LineConn:
    """带行缓冲的文本协议连接，支持 STARTTLS 升级。"""

    def __init__(self, host, port, implicit_tls=False):
        raw = socket.create_connection((host, port), timeout=10)
        if implicit_tls:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            self.sock = ctx.wrap_socket(raw, server_hostname="localhost")
        else:
            self.sock = raw
        self.sock.settimeout(15)
        self.buf = b""

    def starttls(self):
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        self.sock = ctx.wrap_socket(self.sock, server_hostname="localhost")
        self.buf = b""

    def send(self, line):
        if isinstance(line, str):
            line = line.encode()
        self.sock.sendall(line + b"\r\n")

    def send_raw(self, data):
        self.sock.sendall(data)

    def readline(self, timeout=15):
        self.sock.settimeout(timeout)
        while b"\n" not in self.buf:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("connection closed")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\n", 1)
        return line.rstrip(b"\r")

    def read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("connection closed")
            self.buf += chunk
        data, self.buf = self.buf[:n], self.buf[n:]
        return data

    def read_until_tag(self, tag, timeout=15):
        lines = []
        while True:
            line = self.readline(timeout)
            while line.endswith(b"}") and b"{" in line:
                n = int(line[line.rfind(b"{") + 1 : -1].decode())
                data = self.read_exact(n)
                lines.append(line + b"\r\n" + data)
                line = self.readline(timeout)
            lines.append(line)
            if line.startswith(tag.encode() + b" "):
                return lines

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass


def mock_state():
    with urllib.request.urlopen(MOCK + "/__state") as r:
        return json.loads(r.read())

def set_web_star(email_id, star):
    """直接改模拟服务端的星标，模拟用户在网页端操作（不经过桥接 IMAP）。"""
    req = urllib.request.Request(
        MOCK + "/__set_star",
        data=json.dumps({"emailId": email_id, "star": star}).encode(),
        headers={"Content-Type": "application/json"}, method="POST",
    )
    with urllib.request.urlopen(req) as r:
        r.read()



def imap_login(user=USER, password=PASSWORD, tag="a1", port=IMAP_PORT):
    c = LineConn("127.0.0.1", port)
    c.readline()
    c.send(f'{tag} LOGIN "{user}" "{password}"')
    lines = c.read_until_tag(tag)
    ok = lines[-1].startswith(tag.encode() + b" OK")
    return c, ok, b"\n".join(lines)


def select(c, tag, mailbox):
    c.send(f'{tag} SELECT "{mailbox}"')
    lines = c.read_until_tag(tag)
    return b"\n".join(lines)


def exists_count(select_text):
    for line in select_text.split(b"\n"):
        if line.startswith(b"* ") and line.endswith(b" EXISTS"):
            return int(line.split()[1])
    return -1


# ---------------- 多邮箱模式 ----------------

def test_imap_multi():
    print("== IMAP 多邮箱模式（文件夹） ==")
    c, ok, _ = imap_login()
    check(ok, "透传登录 admin@example.com 成功")
    c.send("a2 CAPABILITY")
    lines = c.read_until_tag("a2")
    check(any(b"IMAP4rev1" in l for l in lines), "CAPABILITY 含 IMAP4rev1")

    # LIST：INBOX/Sent 聚合 + 每个邮箱一个文件夹
    c.send('a3 LIST "" "*"')
    lines = c.read_until_tag("a3")
    joined = b"\n".join(lines)
    for name in [
        b'"INBOX"',
        b'"Sent"',
        b'"Trash"',
        b'"admin@example.com"',
        b'"Sent:admin@example.com"',
        b'"alias@example.com"',
        b'"Sent:alias@example.com"',
    ]:
        check(name in joined, f"LIST 含文件夹 {name.decode()}")
    check(b'(\\HasNoChildren) "/" "admin@example.com"' in joined, "邮箱文件夹带 \\HasNoChildren")
    check(b'(\\HasNoChildren) "/" "INBOX"' in joined, "INBOX 带 \\HasNoChildren")

    check(b'"Trash"' in joined and b'\\Trash' in joined, "LIST 暴露回收站 Trash 和 \\Trash 属性")
    c.send('a3s LIST (SPECIAL-USE) "" "*"')
    special_lines = c.read_until_tag("a3s")
    special_joined = b"\n".join(special_lines)
    check(
        b"a3s OK" in special_lines[-1] and b'"Trash"' in special_joined and b'"Sent"' in special_joined and b'"admin@example.com"' not in special_joined,
        "LIST (SPECIAL-USE) 只返回 Trash 与 Sent 特殊用途邮箱",
    )

    # 各文件夹的邮件数
    s = select(c, "a4", "INBOX")
    check(exists_count(s) == 3, f"INBOX（聚合）3 封: {exists_count(s)}")
    check(b"READ-WRITE" in s and b"UIDVALIDITY " in s, "SELECT 返回 UIDVALIDITY / READ-WRITE")

    check(exists_count(select(c, "a5", "admin@example.com")) == 2, "admin@example.com 有 2 封")
    check(exists_count(select(c, "a6", "Sent:admin@example.com")) == 1, "Sent:admin@example.com 有 1 封")
    ms = msgid_to_uid(c, "a6bm")
    c.send(f"a6b UID FETCH {ms['sent3@example.com']} (FLAGS)")
    check(
        b"\\Seen" in b"\n".join(c.read_until_tag("a6b")),
        "已发送邮件（cloud-mail 里 unread 默认 0）在 IMAP 中视为 \\Seen",
    )
    check(exists_count(select(c, "a7", "alias@example.com")) == 1, "alias@example.com 有 1 封")
    check(exists_count(select(c, "a8", "Sent:alias@example.com")) == 0, "Sent:alias@example.com 为 0 封")
    c.send('a9 SELECT "nope@example.com"')
    check(b"a9 NO" in c.read_until_tag("a9")[-1], "不存在的文件夹返回 NO")

    # 摘要（full=0）快照被 ENVELOPE 渲染后，不能污染头/BODYSTRUCTURE/大小缓存：
    # 否则之后补齐的完整记录仍会拿到 text/plain 的残缺渲染，客户端 header 与 body 不一致。
    select(c, "a9a", "INBOX")
    ma = msgid_to_uid(c, "a9am")
    c.send(f"a9b UID FETCH {ma['msg1@ext.com']} (ENVELOPE)")
    check(b"ENVELOPE (" in b"\n".join(c.read_until_tag("a9b")), "摘要快照可取 ENVELOPE")
    c.send(f"a9c UID FETCH {ma['msg1@ext.com']} (RFC822.HEADER BODYSTRUCTURE RFC822.SIZE)")
    raw9c = b"\n".join(c.read_until_tag("a9c"))
    check(
        b'boundary="=_cm_1_alt"' in raw9c,
        f"完整记录的 RFC822.HEADER 仍为 multipart/alternative: {raw9c[:120]!r}",
    )
    check(b'"HTML"' in raw9c, "完整记录的 BODYSTRUCTURE 仍含 text/html 分区")
    m = re.search(rb"RFC822\.SIZE (\d+)", raw9c)
    declared = int(m.group(1)) if m else -1
    c.send(f"a9d UID FETCH {ma['msg1@ext.com']} BODY.PEEK[]")
    raw9d = b"\n".join(c.read_until_tag("a9d"))
    m2 = re.search(rb"BODY\[\] \{(\d+)\}", raw9d)
    actual = int(m2.group(1)) if m2 else -2
    check(
        declared == actual and declared > 100,
        f"RFC822.SIZE 与实际 BODY[] 一致: {declared} vs {actual}",
    )

    # 回到聚合 INBOX，做标准 IMAP 操作（IMAP UID 为文件夹内独立分配的单调 UID，不等于上游 email_id）
    select(c, "a10", "INBOX")
    m = msgid_to_uid(c, "a10m")
    u1, u2, u4 = m["msg1@ext.com"], m["msg2@ext.com"], m["msg4@ext.com"]
    check(len({u1, u2, u4}) == 3, "不同邮件在聚合 INBOX 内映射到不同 IMAP UID")

    c.send("a11 UID FETCH 1:* (FLAGS UID RFC822.SIZE ENVELOPE BODYSTRUCTURE)")
    lines = c.read_until_tag("a11")
    joined = b"\n".join(lines)
    check(all(f"UID {u}".encode() in joined for u in (u1, u2, u4)), "聚合 INBOX 返回全部映射 UID")
    check(b"ENVELOPE (" in joined and b"BODYSTRUCTURE" in joined, "含 ENVELOPE / BODYSTRUCTURE")

    c.send(f"a12 UID FETCH {u1} (BODY[])")
    joined = b"\n".join(c.read_until_tag("a12"))
    check(b"hi there" in joined, "BODY[] 含正文")

    c.send(f"a13 UID FETCH {u2} (BODY.PEEK[])")
    joined = b"\n".join(c.read_until_tag("a13"))
    check(b"report.txt" in joined and b"cmVwb3J0IGJvZHkK" in joined, "附件 BODY[] 正常")

    # 数字 section（客户端常只抓正文分片）
    c.send(f"a13a UID FETCH {u2} (BODY.PEEK[1.1])")
    joined = b"\n".join(c.read_until_tag("a13a"))
    check(b"BODY[1.1]" in joined and b"see attached" in joined, "BODY[1.1] 取到 text/plain 正文")
    c.send(f"a13b UID FETCH {u2} (BODY.PEEK[2.MIME])")
    joined = b"\n".join(c.read_until_tag("a13b"))
    check(b"Content-Disposition: attachment" in joined, "BODY[2.MIME] 取到附件 MIME 头")
    c.send(f"a13c UID FETCH {u1} (BODY.PEEK[1])")
    joined = b"\n".join(c.read_until_tag("a13c"))
    check(b"hi there" in joined, "非 multipart 消息的 BODY[1] 即正文")

    c.send(f"a14 UID FETCH {u2} (BODY.PEEK[HEADER.FIELDS (SUBJECT FROM)]<0.1000>)")
    joined = b"\n".join(c.read_until_tag("a14"))
    check(b"Subject: Report attached" in joined and b"Date:" not in joined, "HEADER.FIELDS 过滤正常")

    c.send('a15 UID SEARCH SUBJECT "Hello"')
    check(c.read_until_tag("a15")[0] == f"* SEARCH {u1}".encode(), "UID SEARCH SUBJECT 命中目标邮件")

    c.send("a16 UID SEARCH UNSEEN")
    check(c.read_until_tag("a16")[0] == f"* SEARCH {uids_str([u2, u4])}".encode(), "UID SEARCH UNSEEN 命中未读邮件")

    # 标记已读 / 星标
    c.send(f"a17 UID STORE {u2} +FLAGS (\\Seen)")
    check(b"\\Seen" in b"\n".join(c.read_until_tag("a17")), "STORE +FLAGS \\Seen")
    st = mock_state()
    check({e["emailId"]: e for e in st["emails"]}[2]["unread"] == 1, "已读写回 cloud-mail")

    c.send(f"a18 UID STORE {u2} +FLAGS (\\Flagged)")
    check(b"\\Flagged" in b"\n".join(c.read_until_tag("a18")), "STORE +FLAGS \\Flagged")
    check(2 in mock_state()["stars"], "星标写回 cloud-mail")

    c.send(f"a19 UID FETCH {u2} (FLAGS)")
    joined = b"\n".join(c.read_until_tag("a19"))
    check(b"\\Seen" in joined and b"\\Flagged" in joined, "FLAGS 含 \\Seen \\Flagged")

    # 标记未读通过 /api/email/read unread=0 写回上游；\Answered 不支持仍回 NO
    c.send(f"a19a UID STORE {u2} -FLAGS (\\Seen)")
    check(b"a19a OK" in c.read_until_tag("a19a")[-1], "清除 \\Seen 标记未读返回 OK")
    check({e["emailId"]: e for e in mock_state()["emails"]}[2]["unread"] == 0, "未读状态已写回 cloud-mail unread=0")
    c.send("a19a2 UID SEARCH UNSEEN")
    check(u2 in [int(x) for x in c.read_until_tag("a19a2")[0].split()[2:]], "UID SEARCH UNSEEN 能找到刚标未读的邮件")
    c.send(f"a19a3 UID STORE {u2} +FLAGS (\\Seen)")
    check(b"a19a3 OK" in c.read_until_tag("a19a3")[-1], "恢复标记已读 OK")
    check({e["emailId"]: e for e in mock_state()["emails"]}[2]["unread"] == 1, "已读恢复写回 cloud-mail unread=1")
    c.send(f"a19b UID STORE {u2} +FLAGS (\\Answered)")
    check(b"a19b NO" in c.read_until_tag("a19b")[-1], "\\Answered 被拒绝")
    c.send(f"a19c UID FETCH {u2} (FLAGS)")
    joined = b"\n".join(c.read_until_tag("a19c"))
    check(
        b"\\Seen" in joined and b"\\Flagged" in joined and b"\\Answered" not in joined,
        "被拒绝的 \\Answered STORE 未改变 FLAGS",
    )

    # 删除 + EXPUNGE（删除别名邮箱的邮件 4，验证跨文件夹同步）
    c.send(f"a20 UID STORE {u4} +FLAGS (\\Deleted)")
    check(b"\\Deleted" in b"\n".join(c.read_until_tag("a20")), "标记 \\Deleted")
    c.send(f"a21 UID EXPUNGE {u4}")
    joined = b"\n".join(c.read_until_tag("a21"))
    check(b"EXPUNGE" in joined, "UID EXPUNGE 返回 EXPUNGE")
    st = mock_state()
    check(any(4 in r for r in st["deleted"]), "删除已调用 cloud-mail")
    check(exists_count(select(c, "a22", "alias@example.com")) == 0, "别名文件夹同步移除该邮件")

    c.send("a23 STATUS INBOX (MESSAGES UNSEEN UIDNEXT UIDVALIDITY)")
    joined = b"\n".join(c.read_until_tag("a23"))
    m_next = re.search(rb"UIDNEXT (\d+)", joined)
    check(b"MESSAGES 2" in joined and m_next and int(m_next.group(1)) >= 4, f"STATUS 正确且 UIDNEXT 单调不减: {joined[-80:]!r}")

    # Geary 风格：UID FETCH 未显式请求 UID 时，响应必须隐含返回 UID（RFC 3501 §6.4.8）
    select(c, "a23pre", "INBOX")
    lo, hi = min(u1, u2), max(u1, u2)
    c.send(f"a23a UID FETCH {lo}:{hi} (ENVELOPE)")
    joined = b"\n".join(c.read_until_tag("a23a"))
    check(
        f"UID {u1}".encode() in joined and f"UID {u2}".encode() in joined and b"ENVELOPE (" in joined,
        f"UID FETCH 响应隐含 UID: {joined[:120]!r}",
    )
    c.send(f"a23b UID FETCH {u1} BODY.PEEK[1]<0.256>")
    joined = b"\n".join(c.read_until_tag("a23b"))
    check(f"UID {u1}".encode() in joined and b"BODY[1]<0>" in joined, "UID FETCH body 片段也带 UID")

    # Geary 风格 UID SEARCH：`UID SEARCH UID <range>`
    c.send("a23c UID SEARCH UID 1:*")
    check(c.read_until_tag("a23c")[0] == f"* SEARCH {uids_str([u1, u2])}".encode(), "UID SEARCH UID 1:* 命中现存 UID")
    c.send(f"a23d UID SEARCH UID {u2}:*")
    check(c.read_until_tag("a23d")[0] == f"* SEARCH {u2}".encode(), "UID SEARCH UID 下界过滤")

    # 省略括号的 STATUS（少数客户端）与回显客户端给的邮箱名大小写
    c.send('a23e STATUS "inbox" MESSAGES UNSEEN')
    joined = b"\n".join(c.read_until_tag("a23e"))
    check(
        joined.startswith(b'* STATUS "inbox" (MESSAGES 2 UNSEEN 0)'),
        f"省略括号的 STATUS 正常: {joined[:80]!r}",
    )

    c.send('a24 CREATE "Drafts"')
    check(b"a24 OK" in c.read_until_tag("a24")[-1], "CREATE 自定义文件夹成功")
    c.send('a24r RENAME "Drafts" "DraftsTmp"')
    check(b"a24r OK" in c.read_until_tag("a24r")[-1], "RENAME 自定义文件夹成功")
    c.send('a24d DELETE "DraftsTmp"')
    check(b"a24d OK" in c.read_until_tag("a24d")[-1], "DELETE 自定义文件夹成功")
    c.send("a25 APPEND INBOX")
    check(b"a25 NO" in c.read_until_tag("a25")[-1], "APPEND 被拒绝")

    # 非法登录
    for tag, user, password, desc in [
        ("b1", USER, "wrong", "密码错误"),
        ("b2", "admin", PASSWORD, "用户名不是邮箱"),
        ("b3", "admin@example.com**", PASSWORD, "多个 * 后缀"),
        ("b4", "nobody@example.com", PASSWORD, "账号不存在"),
        ("b5", "extra@example.com*", PASSWORD, "单邮箱模式下邮箱不属于该账号"),
    ]:
        c2 = LineConn("127.0.0.1", IMAP_PORT)
        c2.readline()
        c2.send(f'{tag} LOGIN "{user}" "{password}"')
        last = c2.read_until_tag(tag)[-1]
        check(b" NO " in last, f"{desc} → 拒绝 ({last[:60]!r})")
        c2.close()

    check(select(c, "a26", "INBOX") != b"", "会话仍可用")
    c.close()



def test_starred_folder():
    print("== 星标邮箱 Starred ==")
    c, ok, _ = imap_login(tag="s")
    check(ok, "星标测试登录")
    c.send('l1 LIST "" "Starred"')
    ll = b"\n".join(c.read_until_tag("l1"))
    check(b'"Starred"' in ll and b"\\Flagged" in ll, "LIST 单独匹配 Starred 属性")

    s_sel = select(c, "s2", "Starred")
    m0 = msgid_to_uid(c, "s2m")
    check(exists_count(s_sel) == len(m0) and len(m0) >= 1 and "sent3@example.com" in m0, "Starred 初始显示已加星的邮件")

    select(c, "s3", "INBOX")
    m_in = msgid_to_uid(c, "s3m")
    u2_in = m_in["msg2@ext.com"]
    c.send(f"s4 UID STORE {u2_in} +FLAGS (\\Flagged)")
    c.read_until_tag("s4")
    s_sel2 = select(c, "s5", "Starred")
    m1 = msgid_to_uid(c, "s5m")
    check("msg2@ext.com" in m1 and "sent3@example.com" in m1, "加星后 Starred 实时包含邮件 2")

    u2_star = m1["msg2@ext.com"]
    c.send(f"s6 UID STORE {u2_star} -FLAGS (\\Flagged)")
    c.read_until_tag("s6")
    s_sel3 = select(c, "s7", "Starred")
    check("msg2@ext.com" not in msgid_to_uid(c, "s7m") and 2 not in mock_state()["stars"], "取消星标后邮件从 Starred 与上游星标集合移除")
    emap = {e["emailId"]: e for e in mock_state()["emails"]}
    check(emap[2]["isDel"] == 0, "取消星标不会删除原邮件")
    select(c, "s8", "INBOX")
    check("msg2@ext.com" in msgid_to_uid(c, "s8m"), "邮件 2 仍在原 INBOX")

    m_in2 = msgid_to_uid(c, "s8m2")
    c.send(f's9 UID MOVE {m_in2["msg2@ext.com"]} Starred')
    check(b"s9 NO" in c.read_until_tag("s9")[-1], "MOVE 到 Starred 明确返回 NO")

    c.send('s10 CREATE "Starred"')
    check(b"s10 OK" in c.read_until_tag("s10")[-1], "上游可建同名自定义文件夹 Starred")
    c.send('s11 LIST "" "*Starred"')
    l11 = b"\n".join(c.read_until_tag("s11"))
    check(b'"Folders/Starred"' in l11 and b'"Starred"' in l11, "同名自定义文件夹映射到 Folders/Starred 不遮蔽内置星标")
    c.send('s12 DELETE "Folders/Starred"')
    check(b"s12 OK" in c.read_until_tag("s12")[-1], "清理测试自定义文件夹")

    c.send("s99 LOGOUT")
    c.read_until_tag("s99")
    c.close()


def test_web_star_sync():
    print("== 网页端加/取消星标同步到客户端 ==")
    set_web_star(1, False)
    set_web_star(2, False)
    c, ok, _ = imap_login(tag="w0")
    check(ok, "网页星标同步测试登录")
    select(c, "w1", "INBOX")
    m = msgid_to_uid(c, "w1m")
    u1 = m["msg1@ext.com"]

    # 1. IDLE 在线时网页加星：轮询星标对齐后主动推送包含 \Flagged 的 FETCH 属性更新。
    c.send("w2 IDLE")
    check(c.readline().startswith(b"+ idling"), "INBOX 进入 IDLE")
    set_web_star(1, True)
    got_flag_push = False
    deadline = time.time() + 20
    while time.time() < deadline:
        line = c.readline(timeout=max(1, int(deadline - time.time())))
        if b"FETCH" in line and b"\\Flagged" in line and f"UID {u1}".encode() in line:
            got_flag_push = True
            break
    check(got_flag_push, "网页加星后 IDLE 主动收到该邮件的 \\Flagged 推送")
    c.send("DONE")
    check(b"w2 OK" in c.read_until_tag("w2")[-1], "IDLE 正常结束")

    # 2. 网页取消星标后，客户端 NOOP 触发按需星标对齐并通过 sync_view 推送/更新 FLAGS。
    set_web_star(1, False)
    time.sleep(5.3)  # 越过 5 秒按需同步节流
    c.send("w3 NOOP")
    noop_lines = c.read_until_tag("w3")
    c.send(f"w4 UID FETCH {u1} (FLAGS)")
    f_lines = c.read_until_tag("w4")
    f_join = b"\n".join(f_lines)
    check(not (b"\\Flagged" in f_join), f"网页取消星标后客户端看到 FLAGS 已去掉 \\Flagged: {f_join[:160]!r}")

    # 3. Starred 虚拟目录也已打开缓存时，网页加星通过 NOOP 同步进 Starred，取消后移出。
    select(c, "w5", "Starred")
    set_web_star(2, True)
    time.sleep(5.3)
    c.send("w6 NOOP")
    c.read_until_tag("w6")
    ms = msgid_to_uid(c, "w6m")
    check("msg2@ext.com" in ms, "网页给邮件 2 加星后 Starred 目录同步出现邮件 2")
    set_web_star(2, False)
    time.sleep(5.3)
    c.send("w7 NOOP")
    c.read_until_tag("w7")
    ms2 = msgid_to_uid(c, "w7m")
    check("msg2@ext.com" not in ms2, "网页取消邮件 2 星标后 Starred 目录同步移除邮件 2")

    c.send("w99 LOGOUT")
    c.read_until_tag("w99")
    c.close()

# ---------------- 回收站与自定义文件夹 ----------------

def imap_utf7_encode(s):
    out = []
    buf = []

    def flush():
        if not buf:
            return
        raw = "".join(buf).encode("utf-16-be")
        token = base64.b64encode(raw).decode().rstrip("=").replace("/", ",")
        out.append("&" + token + "-")
        buf.clear()

    for ch in s:
        code = ord(ch)
        if 0x20 <= code <= 0x7E:
            flush()
            out.append("&-" if ch == "&" else ch)
        else:
            buf.append(ch)
    flush()
    return "".join(out)


def uid_fetch_uids(c, tag):
    c.send(f"{tag} UID FETCH 1:* (UID)")
    lines = c.read_until_tag(tag)
    uids = []
    for line in lines:
        m = re.search(rb"\bUID (\d+)", line)
        if m:
            uids.append(int(m.group(1)))
    return uids


def msgid_to_uid(c, tag):
    """返回 {Message-ID(不含尖括号): 当前文件夹 IMAP UID}。"""
    c.send(f"{tag} UID FETCH 1:* (UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])")
    lines = c.read_until_tag(tag)
    out = {}
    for chunk in lines:
        mu = re.search(rb"\bUID (\d+)", chunk)
        mi = re.search(rb"Message-ID:\s*<([^>]+)>", chunk, re.I)
        if mu and mi:
            out[mi.group(1).decode()] = int(mu.group(1))
    return out


def uids_str(vals):
    return " ".join(str(v) for v in sorted(vals))


def test_trash_and_custom_folders():
    print("== 回收站与自定义文件夹 ==")
    c, ok, _ = imap_login(tag="t0")
    check(ok, "回收站/文件夹测试登录")

    # 中文名称使用 RFC 3501 modified UTF-7， LIST 中不能出现原始 UTF-8 中文。
    folder_cn = "工作"
    folder_enc = imap_utf7_encode(folder_cn)
    check(folder_enc.isascii(), "中文文件夹编码为 ASCII")
    c.send(f'a1 CREATE "{folder_enc}"')
    check(b"a1 OK" in c.read_until_tag("a1")[-1], "CREATE 中文自定义文件夹")
    c.send('a2 LIST "" "*"')
    joined = b"\n".join(c.read_until_tag("a2"))
    check(folder_enc.encode() in joined and folder_cn.encode() not in joined, "LIST 返回 modified UTF-7 中文名")

    # 同名内置邮箱冲突避让：上游允许叫 Trash 的自定义文件夹，桥接映射到 Folders/Trash。
    c.send('a3 CREATE "Trash"')
    check(b"a3 OK" in c.read_until_tag("a3")[-1], "可创建与 Trash 同名的上游自定义文件夹")
    c.send('a4 LIST "" "*"')
    joined = b"\n".join(c.read_until_tag("a4"))
    check(b'"Folders/Trash"' in joined, "冲突文件夹映射到 Folders/Trash 且不遮蔽内置 Trash")

    # 移动普通邮件到中文自定义文件夹：跨账号/跨收发件都走 folderId，不带账号/type 过滤。
    select(c, "a5", "INBOX")
    check(exists_count(select(c, "a5", "INBOX")) == 2, "进入测试前聚合 INBOX 为 2 封（邮件4已在回收站）")
    m_in = msgid_to_uid(c, "a5m")
    c.send(f'a6 UID MOVE {m_in["msg2@ext.com"]} "{folder_enc}"')
    lines = c.read_until_tag("a6")
    check(b"a6 OK" in lines[-1], "MOVE INBOX 邮件到自定义文件夹成功")
    st = mock_state()
    emap = {e["emailId"]: e for e in st["emails"]}
    check(emap[2]["folderId"] > 0 and emap[2]["isDel"] == 0, "邮件2 folderId 已更新且仍在正常邮件中")
    fid = emap[2]["folderId"]
    check(select(c, "a7", folder_enc) != b"" and exists_count(select(c, "a7", folder_enc)) == 1, "SELECT 自定义文件夹可见邮件2")

    # COPY 上游不支持，必须无副作用地拒绝。
    m_box = msgid_to_uid(c, "a7m")
    c.send(f'a8 UID COPY {m_box["msg2@ext.com"]} "INBOX"')
    lines = c.read_until_tag("a8")
    check(b"a8 NO" in lines[-1], "COPY 明确返回 NO 而非伪装成删除/移动")
    check(any(e["emailId"] == 2 and e["folderId"] == fid for e in mock_state()["emails"]), "COPY 失败后邮件未丢")

    # 把发件箱邮件3也移入同一自定义文件夹，验证跨收发件列表。
    select(c, "a9", "Sent")
    m_sent = msgid_to_uid(c, "a9m")
    c.send(f'a10 UID MOVE {m_sent["sent3@example.com"]} "{folder_enc}"')
    check(b"a10 OK" in c.read_until_tag("a10")[-1], "发件箱邮件可移入自定义文件夹")
    check(exists_count(select(c, "a11", folder_enc)) == 2, "自定义文件夹同时含收件和发件")

    # 自定义文件夹移出回默认邮箱（folderId=0，类型/账号保持不变）。
    select(c, "a12", folder_enc)
    m_box2 = msgid_to_uid(c, "a12m")
    c.send(f'a13 UID MOVE {m_box2["sent3@example.com"]} Sent')
    check(b"a13 OK" in c.read_until_tag("a13")[-1], "自定义文件夹邮件移回默认邮箱")
    check(exists_count(select(c, "a14", "Sent")) == 1, "邮件3回到 Sent")

    # 普通邮件 MOVE 到回收站：走软删除 isDel=2，而非直接物理删除。
    select(c, "a15", "INBOX")
    m_in2 = msgid_to_uid(c, "a15m")
    c.send(f'a16 UID MOVE {m_in2["msg1@ext.com"]} Trash')
    lines = c.read_until_tag("a16")
    check(b"a16 OK" in lines[-1] and any(b"EXPUNGE" in l for l in lines), "MOVE 到 Trash 从源邮箱 EXPUNGE")
    emap = {e["emailId"]: e for e in mock_state()["emails"]}
    check(emap[1]["isDel"] == 2, "普通 MOVE 到 Trash 后 isDel=2 而非物理删除")
    trash_sel = select(c, "a17", "Trash")
    m_tr = msgid_to_uid(c, "a17m")
    check("msg1@ext.com" in m_tr and "msg4@ext.com" in m_tr and exists_count(trash_sel) >= 2, "Trash 可见邮件1与原回收站邮件4")

    # 回收站邮件直接 MOVE 到自定义文件夹：先 restore，再 move 到目标 folderId。
    c.send(f'a18 UID MOVE {m_tr["msg1@ext.com"]} "{folder_enc}"')
    check(b"a18 OK" in c.read_until_tag("a18")[-1], "回收站邮件 MOVE 到自定义文件夹")
    st = mock_state()
    check(st["restored"] and 1 in st["restored"][-1], "调用了 /api/email/restore")
    emap = {e["emailId"]: e for e in st["emails"]}
    check(emap[1]["isDel"] == 0 and emap[1]["folderId"] == fid, "邮件1已恢复并位于目标自定义文件夹")

    # 回收站邮件 MOVE 回默认邮箱：恢复到 folderId=0 的原始默认邮箱。
    c.send(f'a19 UID MOVE {m_tr["msg4@ext.com"]} INBOX')
    check(b"a19 OK" in c.read_until_tag("a19")[-1], "回收站 MOVE 到 INBOX")
    # 把邮件4软删回回收站，保持后续单邮箱模式 INBOX=2 的原有基线。
    select(c, "a19b", "INBOX")
    m_in4 = msgid_to_uid(c, "a19bm")
    c.send(f'a19c UID MOVE {m_in4["msg4@ext.com"]} Trash')
    check(b"a19c OK" in c.read_until_tag("a19c")[-1], "邮件4回到回收站作为基线")

    # Trash 内标记删除 + EXPUNGE 必须调用 /trashDelete（而非普通 /delete）。
    select(c, "a20", "Trash")
    m_tr2 = msgid_to_uid(c, "a20m")
    u_tr4 = m_tr2["msg4@ext.com"]
    c.send(f'a21 UID STORE {u_tr4} +FLAGS (\\Deleted)')
    c.read_until_tag("a21")
    c.send(f'a22 UID EXPUNGE {u_tr4}')
    lines = c.read_until_tag("a22")
    check(b"a22 OK" in lines[-1] and any(l.startswith(b"* ") and l.endswith(b" EXPUNGE") for l in lines), "Trash EXPUNGE 返回 EXPUNGE")
    st = mock_state()
    check(any(4 in batch for batch in st["trash_deleted"]), "回收站 EXPUNGE 调用了 trashDelete")
    check(all(e["emailId"] != 4 for e in st["emails"]), "邮件4已从回收站删除")

    # 回收站多页游标：125 封同一 createTime（测试复合游标 emailId 同值切分），
    # 且后续页不返回 total，验证桥接不会把 total 覆盖成 0 或漏页。
    req = urllib.request.Request(
        MOCK + "/__seed_trash", data=json.dumps({"count": 125}).encode(),
        headers={"Content-Type": "application/json"}, method="POST",
    )
    with urllib.request.urlopen(req) as r:
        seeded_ids = json.loads(r.read())["data"]
    time.sleep(5.3)  # 外部写入绕过桥接，越过 SELECT 的 5 秒按需同步节流窗口
    s = select(c, "a23", "Trash")
    check(exists_count(s) == len(seeded_ids), f"Trash 复合游标分页拉全 {len(seeded_ids)} 封: {exists_count(s)}")
    m_seed = msgid_to_uid(c, "a23m")
    sample_id = seeded_ids[60]
    sample_uid = m_seed[f"trash{sample_id}@example.com"]
    c.send(f'a24 UID FETCH {sample_uid} (BODY.PEEK[])')
    raw = b"\n".join(c.read_until_tag("a24"))
    check(f"trash body {sample_id}".encode() in raw, "回收站内邮件可经 /email/message 获取完整正文")

    # 重命名中文文件夹、层级父项 LIST、重名冲突在 RENAME 时拦截。
    folder_new = "归档/项目A"
    folder_new_enc = imap_utf7_encode(folder_new)
    c.send(f'a25 RENAME "{folder_enc}" "{folder_new_enc}"')
    check(b"a25 OK" in c.read_until_tag("a25")[-1], "RENAME 中文为带 / 层级路径")
    c.send('a26 LIST "" "%"')
    list_pct = b"\n".join(c.read_until_tag("a26"))
    parent_enc = imap_utf7_encode("归档").encode()
    check(parent_enc in list_pct and b"\\HasChildren" in list_pct, "LIST % 展示层级父文件夹并标记 HasChildren")
    c.send(f'a27 LIST "" "{folder_new_enc}"')
    check(folder_new_enc.encode() in b"\n".join(c.read_until_tag("a27")), "LIST 精确匹配中文层级文件夹")

    # 清理工作文件夹：邮件1仍原封不动移回默认邮箱，单邮箱模式保持基线 INBOX=2。
    select(c, "a28", folder_new)
    check(exists_count(select(c, "a28", folder_new)) == 2, "重命名后按新路径 SELECT 正常且保留邮件1、2")
    select(c, "a28b", "INBOX")  # IMAP 不允许 DELETE 当前选中的邮箱
    c.send(f'a29 DELETE "{folder_new_enc}"')
    check(b"a29 OK" in c.read_until_tag("a29")[-1], "DELETE 自定义文件夹成功")
    emap = {e["emailId"]: e for e in mock_state()["emails"]}
    check(emap[1].get("folderId", 0) == 0 and emap[1]["isDel"] == 0 and emap[2].get("folderId", 0) == 0, "删除自定义文件夹后邮件回到 folderId=0 且未丢失")

    # 删除上游“Trash”自定义文件夹（用映射后的 Folders/Trash 名称）。
    c.send('a30 DELETE "Folders/Trash"')
    check(b"a30 OK" in c.read_until_tag("a30")[-1], "可删除映射后的同名自定义文件夹")
    c.send('a31 SELECT "INBOX"')
    check(b"a31 OK" in c.read_until_tag("a31")[-1], "会话保持可用")
    c.send("a32 LOGOUT")
    c.read_until_tag("a32")
    c.close()




def test_flectar_imap_compatibility():
    print("== Flectar 兼容：UIDPLUS / 单调 UID / COPYUID ==")
    c, ok, _ = imap_login(tag="f0")
    check(ok, "Flectar 兼容测试登录")
    c.send("f1 CAPABILITY")
    cap = b"\n".join(c.read_until_tag("f1"))
    check(b"UIDPLUS" in cap and b"MOVE" in cap, "CAPABILITY 声明 UIDPLUS 与 MOVE")

    # 1. UID EXPUNGE 只清除指定 UID，即使回收站里另一封也被标记了 \Deleted。
    select(c, "f2", "Trash")
    uids = uid_fetch_uids(c, "f2u")
    check(len(uids) >= 2, "Trash 至少有两封可用于安全删除隔离测试")
    m = msgid_to_uid(c, "f2m")
    rev = {v: k for k, v in m.items()}
    u_keep, u_del = uids[0], uids[1]
    eid_del = int(rev[u_del][len("trash"):-len("@example.com")])
    eid_keep = int(rev[u_keep][len("trash"):-len("@example.com")])
    c.send(f"f3 UID STORE {u_keep},{u_del} +FLAGS (\\Deleted)")
    c.read_until_tag("f3")
    c.send(f"f4 UID EXPUNGE {u_del}")
    r4 = c.read_until_tag("f4")
    check(b"f4 OK" in r4[-1], "回收站 UID EXPUNGE 单封返回 OK（Flectar 永久删除路径）")
    st = mock_state()
    check(any(eid_del in batch for batch in st["trash_deleted"]), "trashDelete 收到被指定的邮件 ID")
    check(all(e["emailId"] != eid_del for e in st["emails"]), "目标邮件已从上游回收站删除")
    check(any(e["emailId"] == eid_keep for e in st["emails"]) and u_keep in uid_fetch_uids(c, "f4u"), "同被标记 \\Deleted 但未列入 UID EXPUNGE 的邮件未被误删")
    c.send(f"f4b UID STORE {u_keep} -FLAGS (\\Deleted)")
    c.read_until_tag("f4b")

    # 2. 单调 IMAP UID：先移入一封 emailId 很大的邮件，再移入 email_id=1 的旧邮件，
    # 新邮件拿到的 IMAP UID 必须 >= 移动前 UIDNEXT，并在 COPYUID 中准确返回。
    c.send('f5 CREATE "FlectarBox"')
    check(b"f5 OK" in c.read_until_tag("f5")[-1], "创建 FlectarBox 测试文件夹")
    select(c, "f6", "Trash")
    m_tr = msgid_to_uid(c, "f6m")
    high_msgid = next(k for k in m_tr if k.startswith("trash"))
    c.send(f'f7 UID MOVE {m_tr[high_msgid]} "FlectarBox"')
    check(b"f7 OK" in c.read_until_tag("f7")[-1], "把高 emailId 邮件从回收站恢复并移入 FlectarBox")
    select(c, "f8", "FlectarBox")
    st_res = select(c, "f8s", "FlectarBox")
    m_next1 = re.search(rb"UIDNEXT (\d+)", st_res)
    prev_uidnext = int(m_next1.group(1)) if m_next1 else 2

    select(c, "f9", "INBOX")
    m_in = msgid_to_uid(c, "f9m")
    u1_inbox = m_in["msg1@ext.com"]
    c.send(f'f10 UID MOVE {u1_inbox} "FlectarBox"')
    lines10 = c.read_until_tag("f10")
    tag10 = lines10[-1]
    m_cuid = re.search(rb"\[COPYUID (\d+) (\d+) (\d+)\]", tag10)
    check(m_cuid is not None, f"UID MOVE 返回 COPYUID 响应码: {tag10!r}")

    select(c, "f11", "FlectarBox")
    mb = msgid_to_uid(c, "f11m")
    u1_new = mb["msg1@ext.com"]
    u_high = mb[high_msgid]
    check(u1_new >= prev_uidnext and prev_uidnext > u_high, f"旧 emailId 邮件移入后拿到更大的新 UID: {u1_new} >= {prev_uidnext} > {u_high}")
    check(m_cuid is not None and int(m_cuid.group(2)) == u1_inbox and int(m_cuid.group(3)) == u1_new, "COPYUID 的源 UID 与目标 UID 准确对应")

    c.send('f12 UID SEARCH HEADER Message-ID "<msg1@ext.com>"')
    check(c.read_until_tag("f12")[0] == f"* SEARCH {u1_new}".encode(), "SEARCH HEADER Message-ID 在自定义文件夹命中映射 UID")

    # 清理：邮件 1 移回 INBOX，高 ID 邮件移回 Trash，删除空文件夹，保持单邮箱 INBOX 基线。
    select(c, "f13", "FlectarBox")
    mb2 = msgid_to_uid(c, "f13m")
    c.send(f'f14 UID MOVE {mb2["msg1@ext.com"]} INBOX')
    check(b"f14 OK" in c.read_until_tag("f14")[-1], "测试邮件 1 移回 INBOX")
    c.send(f'f15 UID MOVE {mb2[high_msgid]} Trash')
    check(b"f15 OK" in c.read_until_tag("f15")[-1], "高 ID 测试邮件移回 Trash")
    select(c, "f16", "INBOX")
    check(exists_count(select(c, "f16s", "INBOX")) == 2, "兼容测试后聚合 INBOX 恢复 2 封基线")
    c.send('f17 DELETE "FlectarBox"')
    check(b"f17 OK" in c.read_until_tag("f17")[-1], "删除 FlectarBox 空文件夹")
    c.send("f18 LOGOUT")
    c.read_until_tag("f18")
    c.close()


# ---------------- 单邮箱模式 / SMTP ----------------

def test_single_and_smtp():
    print("== IMAP 单邮箱模式（邮箱*） ==")
    c, ok, _ = imap_login(user="admin@example.com*", tag="s1")
    check(ok, "登录 admin@example.com* 成功")

    c.send('s2 LIST "" "*"')
    joined = b"\n".join(c.read_until_tag("s2"))
    check(joined.count(b"* LIST") == 2, f"单邮箱模式只有 2 个文件夹: {joined!r}")
    check(b'"INBOX"' in joined and b'"Sent"' in joined, "只有 INBOX 与 Sent")
    check(b'"alias@example.com"' not in joined, "不暴露其他邮箱文件夹")

    s = select(c, "s3", "INBOX")
    check(exists_count(s) == 2, f"单邮箱 INBOX 仅 2 封（不含别名邮箱）: {exists_count(s)}")
    check(exists_count(select(c, "s4", "Sent")) >= 1, "单邮箱 Sent 可读")
    c.send("s5 STATUS INBOX (MESSAGES UNSEEN)")
    joined = b"\n".join(c.read_until_tag("s5"))
    check(b"MESSAGES 2" in joined, f"STATUS INBOX: {joined[-50:]!r}")
    c.close()

    print("== SMTP ==")
    c = LineConn("127.0.0.1", SMTP_PORT)
    check(c.readline().startswith(b"220"), "SMTP 问候 220")
    c.send("EHLO test.local")
    lines = []
    while True:
        l = c.readline()
        lines.append(l)
        if l.startswith(b"250 "):
            break
    joined = b"\n".join(lines)
    check(b"AUTH PLAIN LOGIN" in joined, "EHLO 广告 AUTH PLAIN LOGIN")

    c.send("MAIL FROM:<admin@example.com>")
    check(b"530" in c.readline(), "未认证 MAIL 返回 530")

    bad = base64.b64encode(b"\x00admin@example.com\x00wrong").decode()
    c.send(f"AUTH PLAIN {bad}")
    check(c.readline().startswith(b"535"), "错误密码返回 535")

    bad_user = base64.b64encode(b"\x00admin\x00secret").decode()
    c.send(f"AUTH PLAIN {bad_user}")
    check(c.readline().startswith(b"535"), "用户名格式错误返回 535")

    good = base64.b64encode(b"\x00admin@example.com\x00secret").decode()
    c.send(f"AUTH PLAIN {good}")
    check(c.readline().startswith(b"235"), "AUTH PLAIN 成功")

    c.send("MAIL FROM:<admin@example.com>")
    check(c.readline().startswith(b"250"), "MAIL FROM 成功")
    c.send("RCPT TO:<bob@ext.com>")
    check(c.readline().startswith(b"250"), "RCPT TO bob 成功")
    c.send("RCPT TO:<cc@ext.com>")
    check(c.readline().startswith(b"250"), "RCPT TO cc 成功")
    c.send("RCPT TO:<secret@ext.com>")
    check(c.readline().startswith(b"250"), "RCPT TO secret 成功")
    c.send("DATA")
    check(c.readline().startswith(b"354"), "DATA 返回 354")

    body = """From: Admin <admin@example.com>\r
To: Bob <bob@ext.com>\r
Cc: cc@ext.com\r
Subject: =?UTF-8?B?5rWL6K+VIFNNVFAg5Y+R5L+h?=\r
In-Reply-To: <msg1@ext.com>\r
MIME-Version: 1.0\r
Content-Type: multipart/mixed; boundary="BOUND"\r
\r
--BOUND\r
Content-Type: text/plain; charset=utf-8\r
\r
hello smtp 你好\r
..dotline\r
--BOUND\r
Content-Type: text/html; charset=utf-8\r
\r
<b>hello smtp 你好</b>\r
--BOUND\r
Content-Type: text/plain; name="att.txt"\r
Content-Disposition: attachment; filename="att.txt"\r
Content-Transfer-Encoding: base64\r
\r
aGVsbG8gYXR0YWNobWVudA==\r
--BOUND--\r
.\r
""".encode("utf-8")
    c.send_raw(body)
    resp = c.readline()
    check(resp.startswith(b"250"), f"DATA 提交成功: {resp!r}")

    # 非本人 From → 回退到第一个账号
    c.send("RSET")
    c.readline()
    c.send("MAIL FROM:<nobody@other.com>")
    check(c.readline().startswith(b"250"), "非本人 From 被接受（回退）")
    c.send("RCPT TO:<dave@ext.com>")
    c.readline()
    c.send("DATA")
    c.readline()
    c.send_raw(b"From: nobody@other.com\r\nTo: dave@ext.com\r\nSubject: fallback\r\n\r\nfallback body\r\n.\r\n")
    check(c.readline().startswith(b"250"), "回退发信成功")

    c.send("QUIT")
    check(c.readline().startswith(b"221"), "QUIT 返回 221")
    c.close()

    st = mock_state()
    sent = st["sent"]
    last2 = sent[-2:]
    first, second = last2[0], last2[1]
    check(first["accountId"] == 1, f"accountId=1: {first.get('accountId')}")
    check(first["receiveEmail"] == ["bob@ext.com"], f"receiveEmail: {first.get('receiveEmail')}")
    check(first["ccEmail"] == ["cc@ext.com"], f"ccEmail: {first.get('ccEmail')}")
    check(first["bccEmail"] == ["secret@ext.com"], f"bccEmail: {first.get('bccEmail')}")
    check(first["subject"] == "测试 SMTP 发信", f"subject 解码: {first.get('subject')!r}")
    check("hello smtp 你好" in first["text"], f"text 提取: {first.get('text')!r}")
    check("\n.dotline" in first["text"], "dot-stuffing 还原")
    check("<b>hello smtp 你好</b>" in first["content"], "content 提取 HTML")
    check(first["sendType"] == "reply" and first.get("emailId") == 1, "回复语义")
    check(len(first["attachments"]) == 1 and first["attachments"][0]["filename"] == "att.txt", "附件解析")
    check(first["attachments"][0]["content"] == "aGVsbG8gYXR0YWNobWVudA==", "附件 base64 内容")
    check(second["accountId"] == 1 and second["receiveEmail"] == ["dave@ext.com"], "回退发信使用第一个账号")

    # AUTH LOGIN 机制
    c = LineConn("127.0.0.1", SMTP_PORT)
    c.readline()
    c.send("EHLO login-test")
    while True:
        if c.readline().startswith(b"250 "):
            break
    c.send("AUTH LOGIN")
    check(c.readline().startswith(b"334"), "AUTH LOGIN 挑战 1")
    c.send(base64.b64encode(b"admin@example.com").decode())
    check(c.readline().startswith(b"334"), "AUTH LOGIN 挑战 2")
    c.send(base64.b64encode(b"secret").decode())
    check(c.readline().startswith(b"235"), "AUTH LOGIN 成功")
    c.send("QUIT")
    c.readline()
    c.close()

    # 多邮箱模式：From 用别名邮箱 → 使用对应账号（accountId 2）
    c, ok, _ = imap_login()
    check(ok, "多邮箱会话登录")
    m = LineConn("127.0.0.1", SMTP_PORT)
    m.readline()
    m.send("EHLO multi-test")
    while True:
        if m.readline().startswith(b"250 "):
            break
    m.send(f"AUTH PLAIN {good}")
    check(m.readline().startswith(b"235"), "多邮箱 AUTH 成功")
    m.send("MAIL FROM:<alias@example.com>")
    m.readline()
    m.send("RCPT TO:<eve@ext.com>")
    m.readline()
    m.send("DATA")
    m.readline()
    m.send_raw(b"From: alias@example.com\r\nTo: eve@ext.com\r\nSubject: from alias\r\n\r\nalias send\r\n.\r\n")
    check(m.readline().startswith(b"250"), "别名邮箱发信成功")
    m.send("QUIT")
    m.readline()
    m.close()
    st = mock_state()
    check(st["sent"][-1]["accountId"] == 2, f"别名邮箱发送使用 accountId=2: {st['sent'][-1].get('accountId')}")

    # 单邮箱模式：From 用别名邮箱 → 强制使用该单邮箱账号（accountId 1）
    c.close()
    s, ok, _ = imap_login(user="admin@example.com*", tag="s6")
    check(ok, "单邮箱会话登录")
    m = LineConn("127.0.0.1", SMTP_PORT)
    m.readline()
    m.send("EHLO single-test")
    while True:
        if m.readline().startswith(b"250 "):
            break
    good_single = base64.b64encode(b"\x00admin@example.com*\x00secret").decode()
    m.send(f"AUTH PLAIN {good_single}")
    check(m.readline().startswith(b"235"), "单邮箱 AUTH 成功")
    m.send("MAIL FROM:<alias@example.com>")
    m.readline()
    m.send("RCPT TO:<frank@ext.com>")
    m.readline()
    m.send("DATA")
    m.readline()
    m.send_raw(b"From: alias@example.com\r\nTo: frank@ext.com\r\nSubject: single mode\r\n\r\nsingle body\r\n.\r\n")
    check(m.readline().startswith(b"250"), "单邮箱模式发信成功")
    m.send("QUIT")
    m.readline()
    m.close()
    st = mock_state()
    check(st["sent"][-1]["accountId"] == 1, f"单邮箱模式强制使用该邮箱账号: {st['sent'][-1].get('accountId')}")
    s.close()


# ---------------- IDLE ----------------

def test_idle():
    print("== IMAP IDLE ==")
    c, ok, _ = imap_login(tag="a1")
    check(ok, "IDLE 连接登录")
    select(c, "a4", "INBOX")

    other, ok, _ = imap_login(tag="o1")
    check(ok, "第二连接登录")
    select(other, "o2", "INBOX")

    c.send("a5 IDLE")
    check(c.readline().startswith(b"+ idling"), "IDLE 得到 + idling")
    mo = msgid_to_uid(other, "o2m")
    ou1 = mo["msg1@ext.com"]
    other.send(f"o3 UID STORE {ou1} +FLAGS (\\Flagged)")
    other.read_until_tag("o3")
    got = c.readline(timeout=10)
    check(b"FETCH" in got and b"\\Flagged" in got and f"UID {ou1}".encode() in got, f"IDLE 收到标志变化: {got!r}")
    c.send("DONE")
    check(b"a5 OK" in c.read_until_tag("a5")[-1], "IDLE 以 DONE 结束")

    # 发信后 Sent 收到 EXISTS
    select(c, "a6", "Sent")
    c.send("a7 IDLE")
    check(c.readline().startswith(b"+ idling"), "Sent 上 IDLE 正常")

    m = LineConn("127.0.0.1", SMTP_PORT)
    m.readline()
    m.send("EHLO idle-test")
    while True:
        if m.readline().startswith(b"250 "):
            break
    good = base64.b64encode(b"\x00admin@example.com\x00secret").decode()
    m.send(f"AUTH PLAIN {good}")
    m.readline()
    m.send("MAIL FROM:<admin@example.com>")
    m.readline()
    m.send("RCPT TO:<grace@ext.com>")
    m.readline()
    m.send("DATA")
    m.readline()
    m.send_raw(b"From: admin@example.com\r\nTo: grace@ext.com\r\nSubject: idle push\r\n\r\nx\r\n.\r\n")
    check(m.readline().startswith(b"250"), "IDLE 触发用发信成功")
    m.send("QUIT")
    m.readline()
    m.close()

    seen_new = False
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            line = c.readline(timeout=2)
        except socket.timeout:
            break
        if b"EXISTS" in line:
            seen_new = True
            break
    check(seen_new, "发信后 Sent 收到 EXISTS 推送")
    c.send("DONE")
    check(b"a7 OK" in c.read_until_tag("a7")[-1], "IDLE 结束")
    c.send("a8 LOGOUT")
    lines = c.read_until_tag("a8")
    check(any(b"BYE" in l for l in lines), "LOGOUT 返回 BYE")
    c.close()
    other.close()


def test_poll_latest():
    print("== 轮询增量（/email/latest，无 count 扫描） ==")
    c, ok, _ = imap_login(tag="p1")
    check(ok, "增量轮询：登录")
    st = select(c, "p2", "INBOX")
    before = exists_count(st)
    req = urllib.request.Request(
        MOCK + "/__push",
        data=json.dumps({"subject": "poll latest"}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req) as r:
        r.read()
    got = None
    deadline = time.time() + 25
    while time.time() < deadline:
        n = exists_count(select(c, "p3", "INBOX"))
        if n == before + 1:
            got = n
            break
        time.sleep(1)
    check(got == before + 1, f"增量轮询发现新收件（{before} → {got}）")
    c.send("p9 LOGOUT")
    c.read_until_tag("p9")
    c.close()


def test_sync_on_demand():
    print("== 客户端同步（SELECT/STATUS/NOOP 立即拉取最新） ==")
    c, ok, _ = imap_login(tag="s1")
    check(ok, "主动同步：登录")
    before = exists_count(select(c, "s2", "INBOX"))
    time.sleep(5.3)  # 越过 5 秒节流窗口
    req = urllib.request.Request(
        MOCK + "/__push",
        data=json.dumps({"subject": "sync on demand"}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req) as r:
        r.read()
    c.send("s3 NOOP")
    lines = c.read_until_tag("s3")
    check(b"s3 OK" in lines[-1], "NOOP 正常返回")
    # 不等轮询周期，同步命令后立刻 SELECT 应已包含新邮件
    after = exists_count(select(c, "s4", "INBOX"))
    check(after == before + 1, f"同步命令后立即看到新邮件（{before} → {after}）")
    c.send("s9 LOGOUT")
    c.read_until_tag("s9")
    c.close()


def test_tls():
    print("== TLS / STARTTLS ==")
    c = LineConn("127.0.0.1", IMAP_TLS_PORT, implicit_tls=True)
    g = c.readline()
    check(g.startswith(b"* OK") and b"STARTTLS" not in g, "IMAP 隐式 TLS 正常")
    c.send(f't1 LOGIN "{USER}" "{PASSWORD}"')
    check(b"t1 OK" in c.read_until_tag("t1")[-1], "TLS 下 LOGIN 成功")
    check(exists_count(select(c, "t2", "INBOX")) == 3, "TLS 下 SELECT 成功")
    c.send("t3 LOGOUT")
    c.read_until_tag("t3")
    c.close()

    c = LineConn("127.0.0.1", IMAP_PORT)
    g = c.readline()
    check(b"STARTTLS" in g, "明文端口广告 STARTTLS")
    c.send("t4 STARTTLS")
    check(b"t4 OK" in c.readline(), "STARTTLS 被接受")
    c.starttls()
    c.send(f't5 LOGIN "{USER}" "{PASSWORD}"')
    check(b"t5 OK" in c.read_until_tag("t5")[-1], "STARTTLS 后 LOGIN 成功")
    c.send("t6 CAPABILITY")
    check(b"STARTTLS" not in c.read_until_tag("t6")[0], "升级后不再广告 STARTTLS")
    c.close()

    s = LineConn("127.0.0.1", SMTP_TLS_PORT, implicit_tls=True)
    check(s.readline().startswith(b"220"), "SMTP 隐式 TLS 问候正常")
    s.send("EHLO tls")
    lines = []
    while True:
        l = s.readline()
        lines.append(l)
        if l.startswith(b"250 "):
            break
    check(b"STARTTLS" not in b"\n".join(lines), "隐式 TLS 下不广告 STARTTLS")
    good = base64.b64encode(b"\x00admin@example.com\x00secret").decode()
    s.send(f"AUTH PLAIN {good}")
    check(b"235" in s.readline(), "隐式 TLS 下 AUTH 成功")
    s.send("QUIT")
    s.readline()
    s.close()

    s = LineConn("127.0.0.1", SUBMISSION_PORT)
    check(s.readline().startswith(b"220"), "提交端口问候正常")
    s.send("EHLO tls")
    lines = []
    while True:
        l = s.readline()
        lines.append(l)
        if l.startswith(b"250 "):
            break
    check(b"STARTTLS" in b"\n".join(lines), "587 广告 STARTTLS")
    s.send("STARTTLS")
    check(b"220" in s.readline(), "587 STARTTLS 被接受")
    s.starttls()
    s.send("EHLO tls")
    while True:
        if s.readline().startswith(b"250 "):
            break
    s.send(f"AUTH PLAIN {good}")
    check(b"235" in s.readline(), "587 升级后 AUTH 成功")
    s.send("QUIT")
    s.readline()
    s.close()


if __name__ == "__main__":
    if USE_TLS:
        test_tls()
    else:
        test_web_star_sync()
        test_imap_multi()
        test_starred_folder()
        test_trash_and_custom_folders()
        test_flectar_imap_compatibility()
        test_single_and_smtp()
        test_idle()
        test_poll_latest()
        test_sync_on_demand()
    print()
    if FAILED:
        print(f"失败 {len(FAILED)} 项:")
        for f in FAILED:
            print("  -", f)
        sys.exit(1)
    print("全部通过")
