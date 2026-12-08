import sqlite3, json, sys, os
C = os.path.dirname(os.path.abspath(__file__))
db = sqlite3.connect(os.path.join(C, "data", "plex-offline.db"))
db.execute("INSERT INTO kv(key,value) VALUES('account_token','dummy-chaos-token') ON CONFLICT(key) DO UPDATE SET value=excluded.value")
conns = json.dumps([{"uri": "http://127.0.0.1:32555", "local": True, "relay": False}])
db.execute("INSERT OR REPLACE INTO servers(id,name,access_token,owned,connections_json,best_uri,last_seen) VALUES(?,?,?,?,?,NULL,NULL)",
           ("fakepms0chaos0000000000000000001", "FakePMS", "dummy-server-token", 1, conns))
row = db.execute("SELECT value FROM kv WHERE key='settings'").fetchone()
s = json.loads(row[0]) if row else {}
s.update({"media_dir": os.path.join(C, "media"), "sync_interval_secs": 30, "open_ui_on_start": False,
          "min_free_space_mb": 200, "notifications": False, "prevent_sleep_while_downloading": False,
          "web_port": 32590, "max_concurrent_downloads": 2, "download_connections_per_file": 4,
          "subtitle_languages": ["en"], "auto_subtitles": True,
          "yield_to_browsing": True, "bandwidth_limit_kbps": 0})
db.execute("INSERT INTO kv(key,value) VALUES('settings',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (json.dumps(s),))
db.commit()
print(json.dumps(s, indent=1)); print(db.execute("select key from kv").fetchall())
