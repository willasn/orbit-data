import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { Plus, Trash2, Star, RefreshCw, Save, Zap, GitBranch, Bot, Archive, Download, Upload, Check, Info, Mail, Server, Copy, KeyRound, Eye, EyeOff, Power, X, type LucideIcon } from "lucide-react";
import { api } from "../api";
import { useStore, type SettingsSection } from "../store";
import { AUTO_CHECK_UPDATE_KEY } from "./AutoUpdateBanner";
import type { McpStatus, ModelConfig, SyncConfig, UpdateInfo } from "../types";

/** 下载进度事件名，与 Rust 侧 update.rs 的 UPDATE_PROGRESS_EVENT 保持一致。 */
const PROGRESS_EVENT = "update:progress";

interface ProgressPayload {
  chunk: number;
  total: number | null;
}

const blankModel = (): ModelConfig => ({
  id: "",
  name: "",
  base_url: "",
  api_key: "",
  model: "",
  protocol: "openai",
  input_tokens: null,
  output_tokens: null,
  supports_images: false,
});

const blankSync = (): SyncConfig => ({
  remote_url: "",
  branch: "",
  username: "",
  password: "",
  email: "",
});

const SETTINGS_SECTIONS: { key: SettingsSection; label: string; icon: LucideIcon }[] = [
  { key: "about", label: "关于与更新", icon: Info },
  { key: "models", label: "AI 模型", icon: Bot },
  { key: "mcp", label: "MCP 服务", icon: Server },
  { key: "sync", label: "Git 同步", icon: GitBranch },
  { key: "transfer", label: "配置备份", icon: Archive },
];

export default function SettingsView() {
  const { config, settingsSection, openSettings, closeSettings, showToast, init, askConfirm } =
    useStore();
  const [editing, setEditing] = useState<ModelConfig | null>(null);
  const [syncForm, setSyncForm] = useState<SyncConfig>(() => config?.sync ?? blankSync());
  const [testedKey, setTestedKey] = useState("");
  const [status, setStatus] = useState("");
  const [transferStatus, setTransferStatus] = useState("");
  const [busy, setBusy] = useState(false);
  const [version, setVersion] = useState("");
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [updateChecking, setUpdateChecking] = useState(false);
  const [updateInstalling, setUpdateInstalling] = useState(false);
  const [updatePercent, setUpdatePercent] = useState<number | null>(null);
  const [updateError, setUpdateError] = useState("");
  const [autoCheck, setAutoCheck] = useState(
    () => localStorage.getItem(AUTO_CHECK_UPDATE_KEY) !== "off"
  );
  const [mcp, setMcp] = useState<McpStatus | null>(null);
  const [mcpPort, setMcpPort] = useState("");
  const [mcpBusy, setMcpBusy] = useState(false);
  const [showToken, setShowToken] = useState(false);
  const bodyRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    void getVersion().then(setVersion).catch(() => {});
    void api
      .mcpStatus()
      .then((status) => {
        setMcp(status);
        setMcpPort(String(status.port));
      })
      .catch(() => {});
  }, []);

  const models = config?.models ?? [];
  const formKey = JSON.stringify(syncForm);
  const savedKey = JSON.stringify(config?.sync ?? blankSync());
  const formValid = [syncForm.remote_url, syncForm.username, syncForm.password, syncForm.email]
    .every((value) => !!value.trim());

  // 关闭弹窗：先关内层模型编辑弹窗，再检查未保存的 Git 同步配置；点击遮罩、Esc、关闭按钮走同一路径
  const requestClose = useCallback(async () => {
    if (editing) {
      setEditing(null);
      return;
    }
    if (formKey !== savedKey) {
      const ok = await askConfirm({
        title: "放弃未保存的修改",
        message: "Git 同步配置已修改但尚未保存，关闭设置会丢弃这些填写内容。",
        confirmText: "放弃并关闭",
        danger: true,
      });
      if (!ok) return;
    }
    closeSettings();
  }, [editing, formKey, savedKey, askConfirm, closeSettings]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      // 确认框自己处理 Esc，避免连开两个确认
      if (useStore.getState().ask) return;
      void requestClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [requestClose]);

  const updateSync = async (fn: () => Promise<unknown>, ok: string) => {
    setBusy(true);
    try {
      await fn();
      showToast(ok);
      await init();
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const testSync = async () => {
    if (!formValid) {
      showToast("请先填写远程仓库 URL、用户名、密码与邮箱");
      return;
    }
    setBusy(true);
    try {
      const message = await api.syncTest(syncForm);
      setTestedKey(formKey);
      setStatus(message);
      showToast(message);
    } catch (e) {
      setTestedKey("");
      setStatus(`${e}`);
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const saveSync = async () => {
    if (formKey !== testedKey) {
      showToast("请先测试连接，测试成功后才能保存");
      return;
    }
    setBusy(true);
    try {
      await saveSyncForm(syncForm);
      await init();
      showToast("同步配置已保存");
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const runSync = async () => {
    if (formKey !== savedKey) {
      showToast("请先测试连接并保存同步配置");
      return;
    }
    setBusy(true);
    setStatus("");
    try {
      let outcome = await api.syncNow();
      if (outcome.needs_choice) {
        const list = outcome.conflicts
          .map((item) => `· ${item.name}（${item.host}:${item.port}）`)
          .join("\n");
        const keepRemote = await askConfirm({
          title: "同步冲突",
          message: `以下连接在本地与远程的配置不同：\n${list}\n\n选择「保留远程」将使用远程配置并推送；取消则保留本地配置并推送。`,
          confirmText: "保留远程",
        });
        outcome = await api.syncNow(keepRemote ? "remote" : "local");
      }
      setStatus(outcome.message);
      showToast(outcome.message);
      await init();
    } catch (e) {
      setStatus(`${e}`);
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const exportAll = async () => {
    setBusy(true);
    setTransferStatus("");
    try {
      const path = await saveDialog({
        title: "导出全部连接与配置",
        defaultPath: `orbit-data-config-${new Date().toISOString().slice(0, 10)}.json`,
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!path) return;
      const result = await api.exportConfig(path);
      const message = `已导出 ${result.connections} 个连接、${result.models} 个 AI 模型`;
      setTransferStatus(`${message}\n${path}`);
      showToast(message);
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const importAll = async () => {
    setBusy(true);
    setTransferStatus("");
    try {
      const selected = await openDialog({
        title: "选择配置备份文件",
        multiple: false,
        directory: false,
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      const path = Array.isArray(selected) ? selected[0] : selected;
      if (!path) return;
      const ok = await askConfirm({
        title: "覆盖导入配置",
        message:
          "导入会用备份文件覆盖当前全部连接与配置（包括 AI 模型、Git 同步与 MCP 设置），且无法撤销。建议先导出当前配置作为备份。",
        confirmText: "覆盖导入",
        danger: true,
      });
      if (!ok) return;
      const result = await api.importConfig(path);
      await init();
      useStore.getState().pruneStaleConnections();
      void api.mcpStatus().then((next) => {
        setMcp(next);
        setMcpPort(String(next.port));
      }).catch(() => {});
      const message = `已导入 ${result.connections} 个连接、${result.models} 个 AI 模型`;
      setTransferStatus(`${message}\n${path}`);
      showToast(message);
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const checkUpdate = async () => {
    setUpdateChecking(true);
    setUpdateError("");
    setUpdateInfo(null);
    try {
      setUpdateInfo(await api.updateCheck());
    } catch (e) {
      setUpdateError(`${e}`);
    } finally {
      setUpdateChecking(false);
    }
  };

  const installUpdate = async () => {
    setUpdateInstalling(true);
    setUpdatePercent(0);
    setUpdateError("");
    let downloaded = 0;
    let total: number | null = null;
    const off = await listen<ProgressPayload>(PROGRESS_EVENT, (ev) => {
      downloaded += Number(ev.payload?.chunk || 0);
      total = ev.payload?.total ?? total;
      setUpdatePercent(total ? Math.min(100, Math.round((downloaded / total) * 100)) : null);
    });
    try {
      await api.updateInstall();
      off();
    } catch (e) {
      off();
      setUpdateInstalling(false);
      setUpdateError(`${e}`);
    }
  };

  const updateStatus = updateInstalling
    ? updatePercent === null
      ? "正在下载…"
      : `正在下载 ${updatePercent}%`
    : updateError ||
      (updateChecking
        ? "正在检查更新…"
        : updateInfo
          ? updateInfo.has_update
            ? `发现新版本 ${updateInfo.latest}（当前 ${updateInfo.current}）${
                updateInfo.notes ? `\n${updateInfo.notes}` : ""
              }`
            : `当前已是最新版本（${updateInfo.current}）`
          : "尚未检查更新");

  const updateStatusKind = updateError
    ? "error"
    : updateInfo
      ? updateInfo.has_update
        ? "new"
        : "ok"
      : "";

  const toggleAutoCheck = (checked: boolean) => {
    setAutoCheck(checked);
    localStorage.setItem(AUTO_CHECK_UPDATE_KEY, checked ? "on" : "off");
  };

  const mcpConfigJson = () => {
    const url = mcp?.url ?? `http://127.0.0.1:${config?.mcp.port ?? 8787}/mcp`;
    const token = mcp?.token ?? config?.mcp.token ?? "";
    return JSON.stringify(
      {
        mcpServers: {
          "orbit-data": {
            type: "http",
            url,
            headers: { Authorization: `Bearer ${token}` },
          },
        },
      },
      null,
      2
    );
  };

  const copyText = async (text: string) => {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      const area = document.createElement("textarea");
      area.value = text;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.appendChild(area);
      area.select();
      document.execCommand("copy");
      area.remove();
    }
    showToast("已复制到剪贴板");
  };

  const syncMcp = async (status: McpStatus) => {
    setMcp(status);
    setMcpPort(String(status.port));
    await init();
  };

  const toggleMcp = async () => {
    const running = mcp?.running ?? false;
    setMcpBusy(true);
    try {
      const status = running ? await api.mcpStop() : await api.mcpStart();
      await syncMcp(status);
      if (running) {
        showToast("MCP 服务已停止");
      } else if (status.rotated_from) {
        showToast(`端口 ${status.rotated_from} 被占用，已自动切换到 ${status.port}`);
      } else {
        showToast(`MCP 服务已启动：${status.url}`);
      }
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setMcpBusy(false);
    }
  };

  const applyMcpPort = async () => {
    const port = Number(mcpPort);
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      showToast("端口必须是 1-65535 之间的整数");
      return;
    }
    setMcpBusy(true);
    try {
      const status = await api.mcpUpdateSettings(port);
      await syncMcp(status);
      showToast(
        status.rotated_from
          ? `端口 ${status.rotated_from} 被占用，已自动切换到 ${status.port}`
          : `MCP 端口已更新为 ${status.port}`
      );
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setMcpBusy(false);
    }
  };

  const updateMcpReadOnly = async (checked: boolean) => {
    setMcpBusy(true);
    try {
      await syncMcp(await api.mcpUpdateSettings(undefined, checked));
      showToast(checked ? "已开启 MCP 只读模式" : "已关闭 MCP 只读模式");
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setMcpBusy(false);
    }
  };

  const regenerateMcpToken = async () => {
    const ok = await askConfirm({
      title: "更换访问 Token",
      message: "更换后旧的 MCP 配置会立即失效，需要重新复制配置到客户端。确定继续?",
      confirmText: "更换",
      danger: true,
    });
    if (!ok) return;
    setMcpBusy(true);
    try {
      await syncMcp(await api.mcpRegenerateToken());
      showToast("Token 已更换，请重新复制 MCP 配置");
    } catch (e) {
      showToast(`${e}`);
    } finally {
      setMcpBusy(false);
    }
  };

  const selectSection = (key: SettingsSection) => {
    openSettings(key);
    bodyRef.current?.scrollTo({ top: 0 });
  };

  return (
    <div className="modal-mask" onClick={() => void requestClose()}>
      <div
        className="modal settings-modal"
        role="dialog"
        aria-modal="true"
        aria-label="设置"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="settings-header">
          <div className="settings-header-inner">
            <h2>设置</h2>
            <button
              className="icon-btn settings-close"
              title="关闭设置（Esc）"
              aria-label="关闭设置"
              onClick={() => void requestClose()}
            >
              <X size={16} />
            </button>
          </div>
        </div>

        <div className="settings-body" ref={bodyRef}>
          <div className="settings-layout">
            <nav className="settings-nav" aria-label="设置栏目">
              {SETTINGS_SECTIONS.map(({ key, label, icon: Icon }) => (
                <button
                  key={key}
                  className={`settings-nav-item${settingsSection === key ? " active" : ""}`}
                  aria-current={settingsSection === key ? "page" : undefined}
                  onClick={() => selectSection(key)}
                >
                  <Icon size={15} />
                  <span>{label}</span>
                </button>
              ))}
            </nav>
            <div className="settings-content">
            <div className="settings-intro">
              <h1>偏好设置</h1>
              <p>管理应用更新、AI 模型、MCP 服务、配置备份与多设备配置同步</p>
            </div>
        {settingsSection === "about" && (
        <section className="settings-card about-card">
          <div className="card-title">
            <span className="card-title-label"><span className="settings-icon"><Info size={18} /></span>关于与更新</span>
          </div>
          <div className="about-row">
            <div className="about-main">
              <div className="about-version">
                当前版本 <strong>{version || "—"}</strong>
              </div>
              <div className={`about-status${updateStatusKind ? ` ${updateStatusKind}` : ""}`}>
                {updateStatus}
              </div>
            </div>
            <div className="about-actions">
              {updateInfo?.has_update && (
                <button
                  className="btn primary"
                  disabled={updateInstalling}
                  onClick={() => void installUpdate()}
                >
                  {updateInstalling ? "下载中" : "立即更新"}
                </button>
              )}
              <button
                className="btn"
                disabled={updateChecking || updateInstalling}
                onClick={() => void checkUpdate()}
              >
                {updateChecking ? "检查中" : "检查更新"}
              </button>
            </div>
          </div>
          <div className="about-row about-switch-row">
            <span>启动时自动检查更新</span>
            <label className="about-switch">
              <input
                type="checkbox"
                checked={autoCheck}
                onChange={(e) => toggleAutoCheck(e.target.checked)}
              />
              <span className="about-switch-box"><Check size={12} strokeWidth={3} /></span>
            </label>
          </div>
          <div className="about-row about-contact-row">
            <span>联系方式 / 反馈邮箱</span>
            <a className="about-contact-mail" href="mailto:zely@panpan.com">
              <Mail size={14} /> zely@panpan.com
            </a>
          </div>
        </section>
        )}
        {settingsSection === "models" && (
        <section className="settings-card">
          <div className="card-title">
            <span className="card-title-label"><span className="settings-icon"><Bot size={18} /></span>AI 模型</span>
            <button className="btn primary" onClick={() => setEditing(blankModel())}>
              <Plus size={13} /> 添加模型
            </button>
          </div>
          <p className="card-desc">支持 OpenAI Chat Completions、OpenAI Responses 与 Anthropic 协议，可配置模型能力与 token 上限。</p>
          <div className="model-list">
            {models.map((m) => (
              <div key={m.id} className={`model-item${m.id === config?.active_model_id ? " active" : ""}`}>
                <div className="model-info">
                  <div className="model-name">
                    {m.name}
                    {m.id === config?.active_model_id && <span className="tree-tag key">默认</span>}
                  </div>
                  <div className="model-meta">{m.base_url} · {m.model}</div>
                </div>
                <div className="model-actions">
                  {m.id !== config?.active_model_id && (
                    <button
                      className="icon-btn"
                      title="设为默认"
                      onClick={() => updateSync(() => api.setActiveModel(m.id), "已设为默认模型")}
                    >
                      <Star size={14} />
                    </button>
                  )}
                  <button className="icon-btn" title="编辑" onClick={() => setEditing({ ...m })}>
                    ✎
                  </button>
                  <button
                    className="icon-btn danger"
                    title="删除"
                    onClick={() => {
                      void (async () => {
                        const ok = await askConfirm({
                          title: "删除模型",
                          message: `确定删除模型「${m.name}」?该操作不可撤销。`,
                          confirmText: "删除",
                          danger: true,
                        });
                        if (ok) await updateSync(() => api.deleteModel(m.id), "模型已删除");
                      })();
                    }}
                  >
                    <Trash2 size={14} />
                  </button>
                </div>
              </div>
            ))}
            {models.length === 0 && (
              <div className="settings-empty">
                <span className="settings-empty-icon"><Bot size={22} /></span>
                <strong>还没有配置 AI 模型</strong>
                <span>添加模型后，即可在对话中使用 AI 能力</span>
                <button className="btn" onClick={() => setEditing(blankModel())}>
                  <Plus size={13} /> 添加第一个模型
                </button>
              </div>
            )}
          </div>
        </section>
        )}
        {settingsSection === "mcp" && (
        <section className="settings-card">
          <div className="card-title">
            <span className="card-title-label"><span className="settings-icon"><Server size={18} /></span>MCP 服务</span>
            <span className={`mcp-state${mcp?.running ? " on" : ""}`}>
              <span className="mcp-dot" />
              {mcp?.running ? "运行中" : "已停止"}
            </span>
          </div>
          <p className="card-desc">
            将 OrbitData 的连接与查询能力以 MCP（Streamable HTTP）提供给 Claude Code、Cursor 等客户端。
            仅监听 127.0.0.1，访问需携带 Bearer Token；端口被占用时会自动向后轮换。
          </p>
          <div className="form-grid settings-sync-form">
            <label>服务地址</label>
            <div className="mcp-inline">
              <code className="mcp-url">{mcp?.url ?? `http://127.0.0.1:${config?.mcp.port ?? 8787}/mcp`}</code>
              <button className="btn" disabled={mcpBusy} onClick={() => void toggleMcp()}>
                <Power size={13} /> {mcp?.running ? "停止" : "启动"}
              </button>
            </div>
            <label>监听端口</label>
            <div className="mcp-inline">
              <input
                className="mcp-port-input"
                type="number"
                min={1}
                max={65535}
                value={mcpPort}
                onChange={(e) => setMcpPort(e.target.value)}
              />
              <button
                className="btn"
                disabled={mcpBusy || String(mcp?.port ?? "") === mcpPort}
                onClick={() => void applyMcpPort()}
              >
                <Save size={13} /> 应用
              </button>
              <span className="mcp-hint">被占用时自动轮换</span>
            </div>
            <label>访问 Token</label>
            <div className="mcp-inline">
              <input
                readOnly
                type={showToken ? "text" : "password"}
                value={mcp?.token ?? config?.mcp.token ?? ""}
                spellCheck={false}
              />
              <button
                className="icon-btn"
                title={showToken ? "隐藏 Token" : "显示 Token"}
                onClick={() => setShowToken(!showToken)}
              >
                {showToken ? <EyeOff size={14} /> : <Eye size={14} />}
              </button>
              <button
                className="icon-btn"
                title="复制 Token"
                onClick={() => void copyText(mcp?.token ?? config?.mcp.token ?? "")}
              >
                <Copy size={14} />
              </button>
              <button className="btn" disabled={mcpBusy} onClick={() => void regenerateMcpToken()}>
                <KeyRound size={13} /> 更换
              </button>
            </div>
            <label>只读模式</label>
            <label className="mcp-check">
              <input
                type="checkbox"
                checked={mcp?.read_only ?? config?.mcp.read_only ?? false}
                disabled={mcpBusy}
                onChange={(e) => void updateMcpReadOnly(e.target.checked)}
              />
              禁止通过 MCP 执行写入类 SQL / Redis 命令
            </label>
          </div>
          <div className="sync-actions">
            <button className="btn primary" onClick={() => void copyText(mcpConfigJson())}>
              <Copy size={13} /> 一键复制 MCP 配置
            </button>
          </div>
          <details className="mcp-config-preview">
            <summary>查看客户端配置 JSON</summary>
            <pre className="sync-status">{mcpConfigJson()}</pre>
          </details>
        </section>
        )}
        {settingsSection === "sync" && (
        <section className="settings-card">
          <div className="card-title">
            <span className="card-title-label"><span className="settings-icon"><GitBranch size={18} /></span>Git 同步</span>
          </div>
          <p className="card-desc">
            将数据库连接与 AI 模型配置同步到 Git 仓库，实现多设备共享。配置包含敏感信息，请使用私有仓库。
          </p>
          <div className="form-grid settings-sync-form">
            <label>远程仓库 URL</label>
            <input
              value={syncForm.remote_url}
              onChange={(e) => setSyncForm({ ...syncForm, remote_url: e.target.value })}
              placeholder="https://github.com/your-user/your-repo.git"
            />
            <label>分支</label>
            <input
              value={syncForm.branch}
              onChange={(e) => setSyncForm({ ...syncForm, branch: e.target.value })}
              placeholder="留空使用 main，不存在时自动新建"
            />
            <label>用户名</label>
            <input
              value={syncForm.username}
              onChange={(e) => setSyncForm({ ...syncForm, username: e.target.value })}
              placeholder="Git 用户名或账号"
            />
            <label>密码 / 访问令牌</label>
            <input
              type="password"
              value={syncForm.password}
              onChange={(e) => setSyncForm({ ...syncForm, password: e.target.value })}
              placeholder="Git 密码或访问令牌"
            />
            <label>邮箱</label>
            <input
              value={syncForm.email}
              onChange={(e) => setSyncForm({ ...syncForm, email: e.target.value })}
              placeholder="提交作者邮箱"
            />
          </div>
          <div className="sync-actions">
            <button className="btn" disabled={busy || !formValid} onClick={() => void testSync()}>
              <Zap size={13} /> 测试连接
            </button>
            <button
              className="btn"
              disabled={busy || !formValid || formKey !== testedKey}
              onClick={() => void saveSync()}
            >
              <Save size={13} /> 保存
            </button>
            <button
              className="btn primary"
              disabled={busy || formKey !== savedKey}
              onClick={() => void runSync()}
            >
              <RefreshCw size={13} /> 同步
            </button>
          </div>
          {status && <pre className="sync-status">{status}</pre>}
        </section>
        )}
        {settingsSection === "transfer" && (
        <section className="settings-card">
          <div className="card-title">
            <span className="card-title-label"><span className="settings-icon"><Archive size={18} /></span>配置备份</span>
          </div>
          <p className="card-desc">
            将全部数据库连接、AI 模型、Git 同步与 MCP 设置导出为单个 JSON 文件，用于备份或迁移到其他设备。
            文件包含明文密码与访问令牌，请妥善保管，不要上传到公开位置。
          </p>
          <div className="sync-actions">
            <button className="btn primary" disabled={busy} onClick={() => void exportAll()}>
              <Download size={13} /> 导出全部配置
            </button>
            <button className="btn" disabled={busy} onClick={() => void importAll()}>
              <Upload size={13} /> 从备份导入
            </button>
          </div>
          {transferStatus && <pre className="sync-status">{transferStatus}</pre>}
        </section>
        )}
            </div>
          </div>
        </div>
      </div>

      {editing && (
        <ModelEditDialog
          model={editing}
          onClose={() => setEditing(null)}
          onSave={async (m) => {
            await api.saveModel(m);
            await init();
            setEditing(null);
            showToast("模型已保存");
          }}
        />
      )}
    </div>
  );
}

async function saveSyncForm(sync: SyncConfig) {
  // 同步配置随主配置一起由后端持久化:通过 set 专用通道(复用 save_model 会污染 models,故直接走 Tauri 命令)
  const { invoke } = await import("@tauri-apps/api/core");
  await invoke("save_sync_config", { sync });
}

function ModelEditDialog({
  model,
  onClose,
  onSave,
}: {
  model: ModelConfig;
  onClose: () => void;
  onSave: (m: ModelConfig) => Promise<void>;
}) {
  const [form, setForm] = useState<ModelConfig>(model);
  const [testedConfig, setTestedConfig] = useState<string | null>(null);
  const [testStatus, setTestStatus] = useState("");
  const [busy, setBusy] = useState(false);
  const configKey = JSON.stringify(form);
  const valid = !!form.name.trim() && !!form.base_url.trim() && !!form.model.trim() &&
    [form.input_tokens, form.output_tokens].every((value) => value === null || (Number.isInteger(value) && value >= 1 && value <= 4294967295));
  const suffixHelp = {
    openai: "填写基础地址（OpenAI 官方以 /v1 结尾）；自动追加 /chat/completions，请勿重复填写。",
    openai_responses: "填写基础地址（OpenAI 官方以 /v1 结尾）；自动追加 /responses，请勿重复填写。",
    anthropic: "填写基础地址（Anthropic 官方以 /v1 结尾）；自动追加 /messages，请勿重复填写。",
    gemini: "旧配置：填写含版本号的基础地址（通常以 /v1beta 结尾）；自动追加 /models/{模型 ID}:generateContent。",
  }[form.protocol];

  const test = async () => {
    setBusy(true);
    setTestStatus("正在测试模型…");
    setTestedConfig(null);
    try {
      await api.testModel(form);
      setTestedConfig(configKey);
      setTestStatus("测试成功，可以保存");
    } catch (e) {
      setTestStatus(`测试失败：${e}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-mask" onClick={onClose}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <h3>{model.id ? "编辑模型" : "添加模型"}</h3>
        <div className="form-grid">
          <label>名称 *</label>
          <input value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} placeholder="例如 GPT-4o" />
          <label>协议 *</label>
          <select value={form.protocol} onChange={(e) => setForm({ ...form, protocol: e.target.value as ModelConfig["protocol"] })}>
            <option value="openai">OpenAI（Chat Completions）</option>
            <option value="openai_responses">OpenAI Responses</option>
            <option value="anthropic">Anthropic</option>
            {form.protocol === "gemini" && <option value="gemini">Gemini（旧配置）</option>}
          </select>
          <label>接口地址 *</label>
          <div className="model-url-field">
            <input value={form.base_url} onChange={(e) => setForm({ ...form, base_url: e.target.value })} placeholder={form.protocol === "gemini" ? "https://api.example.com/v1beta" : "https://api.example.com/v1"} />
            <span className="model-url-help">{suffixHelp}</span>
          </div>
          <label>API Key</label>
          <input type="password" value={form.api_key} onChange={(e) => setForm({ ...form, api_key: e.target.value })} />
          <label>模型 ID *</label>
          <input value={form.model} onChange={(e) => setForm({ ...form, model: e.target.value })} placeholder="gpt-4o-mini / deepseek-chat …" />
          <label>输入 token 大小</label>
          <input type="number" min="1" step="1" value={form.input_tokens ?? ""} onChange={(e) => setForm({ ...form, input_tokens: e.target.value === "" ? null : Number(e.target.value) })} placeholder="留空跟随模型" />
          <label>输出 token 大小</label>
          <input type="number" min="1" step="1" value={form.output_tokens ?? ""} onChange={(e) => setForm({ ...form, output_tokens: e.target.value === "" ? null : Number(e.target.value) })} placeholder={form.protocol === "anthropic" ? "留空使用 4096（协议必填）" : "留空跟随模型"} />
          <label>支持图片输入</label>
          <input type="checkbox" checked={form.supports_images} onChange={(e) => setForm({ ...form, supports_images: e.target.checked })} />
        </div>
        <div className="modal-actions">
          <span className="model-test-status" role="status">{testedConfig !== configKey && testStatus === "测试成功，可以保存" ? "配置已修改，请重新测试" : testStatus}</span>
          <button className="btn" onClick={onClose}>取消</button>
          <button className="btn" disabled={!valid || busy} onClick={test}>{busy && testStatus === "正在测试模型…" ? "测试中…" : "测试"}</button>
          <button
            className="btn primary"
            disabled={!valid || busy || testedConfig !== configKey}
            onClick={async () => {
              setBusy(true);
              try {
                await onSave(form);
              } catch (e) {
                setTestStatus(`保存失败：${e}`);
                setBusy(false);
              }
            }}
          >
            保存
          </button>
        </div>
      </div>
    </div>
  );
}
