import React, { useEffect, useState } from "react";
import { api } from "./api.js";

export function BackupsPage({ token, t, owner }) {
  const [rows, setRows] = useState([]);
  const [hook, setHook] = useState({ url: "", secret: "", allow_private: false, secret_set: false });
  const [phase, setPhase] = useState("loading");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);

  async function reload() {
    const [backups, webhook] = await Promise.all([
      api("/api/backups", { token }),
      api("/api/webhook", { token }),
    ]);
    setRows(backups.backups || []);
    setHook({ url: webhook.url || "", secret: "", allow_private: !!webhook.allow_private, secret_set: !!webhook.secret_set });
    setPhase("ready");
  }

  useEffect(() => {
    if (!owner) { setPhase("ready"); return undefined; }
    let stop = false;
    reload().catch(() => { if (!stop) setPhase("error"); });
    return () => { stop = true; };
  }, [token, owner]);

  async function backupNow() {
    setBusy(true);
    setNote("");
    try {
      await api("/api/backups", { token, method: "POST", body: {} });
      await reload();
      setNote(t("saved"));
    } catch (err) {
      setNote(err.message || t("failed"));
    } finally {
      setBusy(false);
    }
  }

  async function restore(name) {
    if (!window.confirm(t("restoreWarn"))) return;
    setBusy(true);
    setNote("");
    try {
      await api(`/api/backups/${encodeURIComponent(name)}/restore`, { token, method: "POST", body: {} });
      await reload();
      setNote(t("saved"));
    } catch (err) {
      setNote(err.message || t("failed"));
    } finally {
      setBusy(false);
    }
  }

  async function download(name) {
    const res = await fetch(`/api/backups/${encodeURIComponent(name)}`, { headers: { Authorization: `Bearer ${token}` } });
    if (!res.ok) {
      setNote(t("failed"));
      return;
    }
    const blob = await res.blob();
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = name;
    link.click();
    URL.revokeObjectURL(url);
  }

  async function saveHook(e) {
    e.preventDefault();
    setBusy(true);
    setNote("");
    try {
      const body = { url: hook.url, allow_private: hook.allow_private };
      if (hook.secret) body.secret = hook.secret;
      const saved = await api("/api/webhook", { token, method: "PUT", body });
      setHook({ url: saved.url || "", secret: "", allow_private: !!saved.allow_private, secret_set: !!saved.secret_set });
      setNote(t("saved"));
    } catch (err) {
      setNote(err.message || t("failed"));
    } finally {
      setBusy(false);
    }
  }

  if (!owner) return <p className="state state-empty">{t("ownerOnly")}</p>;
  if (phase === "loading") return <p className="state">{t("loading")}</p>;
  if (phase === "error") return <p className="err" role="alert">{t("failed")}</p>;

  return (
    <section className="stage">
      <article className="panel">
        <h2>{t("backups")}</h2>
        <p className="hint">{t("nightly")}</p>
        <div className="row">
          <button type="button" disabled={busy} onClick={backupNow}>{t("backupNow")}</button>
        </div>
        {rows.length === 0 ? <p className="state state-empty">{t("backupEmpty")}</p> : (
          <ul className="plain">
            {rows.map((row) => (
              <li key={row.name} className="backup-row">
                <span className="ltr" dir="ltr">{row.name}</span>
                <button type="button" className="ghost" onClick={() => download(row.name)}>{t("download")}</button>
                <button type="button" disabled={busy} onClick={() => restore(row.name)}>{t("restore")}</button>
              </li>
            ))}
          </ul>
        )}
      </article>
      <form className="panel" onSubmit={saveHook}>
        <h2>{t("webhook")}</h2>
        <p className="hint">{t("webhookHint")}</p>
        <label className="field">{t("webhookUrl")}
          <input className="ltr" dir="ltr" value={hook.url} onChange={(e) => setHook({ ...hook, url: e.target.value })} placeholder="https://example.com/hook" />
        </label>
        <label className="field">{t("webhookSecret")}
          <input type="password" className="ltr" dir="ltr" value={hook.secret} onChange={(e) => setHook({ ...hook, secret: e.target.value })} autoComplete="new-password" placeholder={hook.secret_set ? t("secretSet") : ""} />
        </label>
        <p className="hint">{t("secretOnce")}</p>
        <label className="check">
          <input type="checkbox" checked={hook.allow_private} onChange={(e) => setHook({ ...hook, allow_private: e.target.checked })} />
          {t("allowPrivateWebhook")}
        </label>
        <div className="row">
          <button type="submit" disabled={busy}>{t("save")}</button>
        </div>
      </form>
      {note ? <p className={note === t("saved") ? "hint" : "err"} role={note === t("saved") ? "status" : "alert"}>{note}</p> : null}
    </section>
  );
}
