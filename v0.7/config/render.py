#!/usr/bin/env python3
"""Macross.yaml から各コンテナの設定ファイルを生成する（docker compose の config サービス）。

使い方: render.py <Macross.yaml> <出力フォルダ>

生成するもの:
  <出力>/janus/*.jcfg   Janus Gateway
  <出力>/Caddyfile      Caddy（HTTPS / ドメイン）
  <出力>/grafana.ini    Grafana（URL）
  <出力>/monitoring/    Prometheus・Grafana の設定とダッシュボード（イメージに入れたものの写し。
                        Kubernetes で動かすとき用。docker compose はリポジトリの monitoring/ を直接使う）
"""
import os
import shutil
import sys
from urllib.parse import urlparse

import yaml


def fail(msg):
    print(f"[Macross.yaml エラー] {msg}", file=sys.stderr)
    sys.exit(1)


def q(value):
    """libconfig の文字列リテラル"""
    return '"' + str(value).replace("\\", "\\\\").replace('"', '\\"') + '"'


def write(path, body):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(body.lstrip())
    os.chmod(path, 0o644)


# ---------------------------------------------------------------- Janus
def render_janus(cfg, out):
    janus = cfg.get("janus") or {}

    url = urlparse(janus.get("url", "http://127.0.0.1:8088/janus"))
    public_ip = str(janus.get("public_ip") or "").strip()
    rtp_range = str(janus.get("rtp_port_range") or "20000-20200")
    # 共有イベントループ（既定 4）。0 なら接続ごとにスレッドを作る（Janus の既定。人数が多いと CPU を食う）
    event_loops = int(janus.get("event_loops", 4) or 0)
    # 音声を WebSocket で運ぶとき、ブラウザは Janus に直接つながらない（Macross サーバが plain RTP で中継する）
    ws_audio = str((cfg.get("audio") or {}).get("transport") or "webrtc").strip().lower() == "websocket"
    if not public_ip and not ws_audio:
        print("[警告] janus.public_ip が未設定です。外部からの音声が届かない可能性があります", file=sys.stderr)

    nat = []
    if public_ip:
        nat += [f"nat_1_1_mapping = {q(public_ip)}", "keep_private_host = true"]
    nat.append('ice_ignore_list = "vmnet,docker,veth,br-"')
    nat_block = "\n    ".join(nat)

    write(f"{out}/janus.jcfg", f"""
general: {{
    configs_folder = {q(out)}
    log_to_stdout = true
    debug_level = 4
    session_timeout = 60
    event_loops = {event_loops}
    server_name = "Macross"
}}
media: {{
    rtp_port_range = {q(rtp_range)}
}}
nat: {{
    {nat_block}
}}
plugins: {{
    disable = "libjanus_echotest.so,libjanus_videocall.so,libjanus_videoroom.so,libjanus_streaming.so,libjanus_recordplay.so,libjanus_sip.so,libjanus_nosip.so,libjanus_textroom.so,libjanus_voicemail.so,libjanus_duktape.so,libjanus_lua.so"
}}
transports: {{
    disable = "libjanus_websockets.so,libjanus_pfunix.so,libjanus_rabbitmq.so,libjanus_mqtt.so,libjanus_nanomsg.so"
}}
events: {{
    broadcast = false
}}
loggers: {{
    disable = "libjanus_jsonlog.so"
}}
""")
    write(f"{out}/janus.transport.http.jcfg", f"""
general: {{
    json = "compact"
    base_path = {q(url.path or "/janus")}
    http = true
    port = {int(url.port or 8088)}
    ip = {q(url.hostname or "127.0.0.1")}
    https = false
}}
admin: {{
    admin_http = false
}}
cors: {{
}}
""")
    # ルーム（チャンネル）は Macross サーバが起動時・管理画面の操作時に API で作る
    # plain RTP の参加者（WebSocket で音声を運ぶとき）は同じホスト（Pod）の Macross サーバだけなので 127.0.0.1 で受ける
    write(f"{out}/janus.plugin.audiobridge.jcfg", """
general: {
    events = false
    local_ip = "127.0.0.1"
}
""")
    if ws_audio:
        return "音声は WebSocket（Macross サーバが plain RTP で中継。UDP の開放は不要）"
    return f"public_ip={public_ip or '未設定'}, UDP {rtp_range}"


# ---------------------------------------------------------------- Caddy
ROUTES = """
	encode gzip

	# 録音ブラウザ（File Browser）
	handle /files* {
		import admin_only
		reverse_proxy 127.0.0.1:8090
	}

	# 監視ダッシュボード（Grafana）
	handle /grafana* {
		import admin_only
		reverse_proxy 127.0.0.1:3000
	}

	# Macross（ログインの試行制限のため、利用者の IP を X-Real-IP で渡す。v0.7）
	handle {
		reverse_proxy %(app)s {
			header_up X-Real-IP {client_ip}
		}
	}
"""


def render_caddy(cfg, server, domain, mode, path):
    listen = str(server.get("listen") or "127.0.0.1:8080")
    app = listen.replace("0.0.0.0", "127.0.0.1")
    routes = ROUTES % {"app": app}
    head = f"""
# このファイルは Macross.yaml から自動生成されます。直接編集しないでください。

# admin でログインしているかを Macross に問い合わせる
(admin_only) {{
	forward_auth {app} {{
		uri /api/auth/admin
	}}
}}
"""
    if mode == "internal":
        # LAN 内での検証用。Caddy の自己署名 CA で HTTPS（ブラウザで警告が出る）。domain に IP も可
        body = f"{head}\nhttps://{domain} {{\n\ttls internal{routes}}}\n"
    elif mode == "caddy":
        email = str(server.get("acme_email") or "").strip()
        glob = f"{{\n\temail {email}\n}}\n" if email else ""
        body = f"{glob}{head}\n{domain} {{{routes}}}\n"
        # LAN からは IP でも開けるようにする（自己署名証明書）
        for host in server.get("lan_hosts") or []:
            body += f"\nhttps://{str(host).strip()} {{\n\ttls internal{routes}}}\n"
    elif mode == "gateway":
        # Kubernetes の Gateway（HTTPRoute）が TLS を終端する。Caddy は Pod の :8081 で HTTP のみ。
        # Gateway（クラスタ内のプライベートアドレス）が付ける X-Forwarded-For から利用者の IP を取る
        # （付けないと全員が Gateway の IP に見え、ログインの試行制限で全員が止められる。v0.7）
        servers = "\tservers {\n\t\ttrusted_proxies static private_ranges\n\t\tclient_ip_headers X-Forwarded-For\n\t\ttrusted_proxies_strict\n\t}\n"
        body = f"{{\n\tauto_https off\n{servers}}}\n{head}\nhttp://:8081 {{\n{routes}}}\n"
    else:
        # Cloudflare Tunnel が TLS を終端する。Caddy は 127.0.0.1:8081 で HTTP のみ。
        # 同じマシンの cloudflared が付ける Cf-Connecting-IP から利用者の IP を取る（v0.7）
        servers = "\tservers {\n\t\ttrusted_proxies static 127.0.0.1/32 ::1/128\n\t\tclient_ip_headers Cf-Connecting-IP X-Forwarded-For\n\t}\n"
        body = f"{{\n\tauto_https off\n{servers}}}\n{head}\nhttp://:8081 {{\n\tbind 127.0.0.1\n{routes}}}\n"
    write(path, body)


# ---------------------------------------------------------------- Grafana
def render_grafana(domain, path):
    write(path, f"""
; このファイルは Macross.yaml から自動生成されます。直接編集しないでください。
[server]
http_addr = 127.0.0.1
http_port = 3000
domain = {domain}
root_url = https://{domain}/grafana/
serve_from_sub_path = true

; 認証は Caddy が Macross の admin ログインで行う
[auth]
disable_login_form = true

[auth.anonymous]
enabled = true
org_role = Viewer

[dashboards]
default_home_dashboard_path = /var/lib/grafana/dashboards/macross.json

[analytics]
reporting_enabled = false
check_for_updates = false
""")


def main():
    src, out = sys.argv[1], sys.argv[2]
    try:
        with open(src, encoding="utf-8") as f:
            cfg = yaml.safe_load(f) or {}
    except FileNotFoundError:
        fail(f"{src} が見つかりません")
    except yaml.YAMLError as e:
        fail(f"形式が不正です: {e}")

    server = cfg.get("server") or {}
    domain = str(server.get("domain") or "").strip().lower()
    mode = str(server.get("https") or "caddy").strip().lower()
    if not domain:
        fail("server.domain にドメインを設定してください（例: macross.build-maika.jp）")
    if mode not in ("caddy", "tunnel", "internal", "gateway"):
        fail(f"server.https は caddy / tunnel / internal / gateway のいずれかを指定してください（現在: {mode}）")

    janus_info = render_janus(cfg, f"{out}/janus")
    render_caddy(cfg, server, domain, mode, f"{out}/Caddyfile")
    render_grafana(domain, f"{out}/grafana.ini")
    # Kubernetes 用: イメージに入れた Prometheus・Grafana の設定を共有フォルダへ写す
    monitoring = os.environ.get("MACROSS_MONITORING", "/opt/macross/monitoring")
    if os.path.isdir(monitoring):
        shutil.copytree(monitoring, f"{out}/monitoring", dirs_exist_ok=True)

    note = {
        "caddy": "",
        "tunnel": "（Cloudflare Tunnel → http://127.0.0.1:8081）",
        "internal": "（自己署名証明書）",
        "gateway": "（Kubernetes の Gateway → http://:8081）",
    }[mode]
    entry = f"https://{domain}{note}"
    print(f"設定を生成しました: {entry} / Janus {janus_info}")


if __name__ == "__main__":
    main()
