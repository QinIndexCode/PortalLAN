import { invoke } from "@tauri-apps/api/core";
import type {
  AuditLogView,
  LocalNodeStatus,
  PairedDeviceView,
  QrTicketView,
  ReceiveDestination,
  ReceivePolicy,
  SendBatchResponse,
  SpeedLimitMode,
  TempShareInfo,
  ToastState,
  TransferRowView,
  UpdateInfo,
} from "../types";

export const api = {
  getStatus: () => invoke<LocalNodeStatus>("get_status"),
  listDevices: () => invoke<PairedDeviceView[]>("list_devices"),
  listTransfers: () => invoke<TransferRowView[]>("list_transfers"),
  listAuditLogs: () => invoke<AuditLogView[]>("list_audit_logs"),

  openPairingQr: () => invoke<QrTicketView>("open_pairing_qr"),
  closePairing: () => invoke<void>("close_pairing"),
  connectManual: (addr: string, pairIfNew: boolean) =>
    invoke<string>("connect_manual", { addr, pairIfNew }),
  reconnectPeer: (deviceId: string) =>
    invoke<void>("reconnect_peer", { deviceId }),

  pickFiles: (title?: string) =>
    invoke<string[]>("pick_files", { title: title ?? null }),
  pickFolder: (initialDir?: string, title?: string) =>
    invoke<string | null>("pick_folder", { initialDir: initialDir ?? null, title: title ?? null }),

  sendFilesToDevice: (
    deviceId: string,
    paths: string[],
    destination: ReceiveDestination = "default"
  ) => invoke<SendBatchResponse>("send_files_to_device", { deviceId, paths, destination }),
  cancelTransfer: (batchId: string) =>
    invoke<void>("cancel_transfer", { batchId }),

  getToastState: () => invoke<ToastState>("get_toast_state"),
  toastConfirmSend: (deviceId: string, destination: ReceiveDestination = "default") =>
    invoke<SendBatchResponse>("toast_confirm_send", { deviceId, destination }),
  toastDismiss: () => invoke<void>("toast_dismiss"),
  toastResize: (height: number) => invoke<void>("toast_resize", { height }),

  sendClipboardText: (deviceId: string) =>
    invoke<void>("send_clipboard_text", { deviceId }),

  setAgentSendAllowed: (deviceId: string, allowed: boolean) =>
    invoke<void>("set_agent_send_allowed", { deviceId, allowed }),
  setPeerRemoteControl: (deviceId: string, allowed: boolean) =>
    invoke<void>("set_peer_remote_control", { deviceId, allowed }),
  emergencyStopRemoteControl: () =>
    invoke<void>("emergency_stop_remote_control"),
  setReceivePolicy: (deviceId: string, policy: ReceivePolicy) =>
    invoke<void>("set_receive_policy", { deviceId, policy }),
  revokeDevice: (deviceId: string) =>
    invoke<void>("revoke_device", { deviceId }),

  setReceiveRoot: (path: string) =>
    invoke<LocalNodeStatus>("set_receive_root", { path }),
  setWhitelist: (dirs: string[]) =>
    invoke<void>("set_whitelist", { dirs }),
  cleanupOrphans: () =>
    invoke<{ removed_files: number; freed_bytes: number }>("cleanup_orphans"),
  clearHistory: () => invoke<void>("clear_history"),
  setAutoStart: (enabled: boolean) =>
    invoke<boolean>("set_auto_start", { enabled }),
  setContextMenu: (enabled: boolean) =>
    invoke<boolean>("set_context_menu", { enabled }),
  setLocale: (locale: string) =>
    invoke<void>("set_locale", { locale }),
  openPath: (path: string) => invoke<void>("open_path", { path }),
  revealPath: (path: string) => invoke<void>("reveal_path", { path }),

  respondMcpConfirm: (requestId: string, allow: boolean) =>
    invoke<void>("respond_mcp_confirm", { requestId, allow }),
  respondSasConfirm: (requestId: string, allow: boolean) =>
    invoke<void>("respond_sas_confirm", { requestId, allow }),
  copyBridgeConfig: () => invoke<string>("get_bridge_config_snippet"),

  getAvailableUpdate: () => invoke<UpdateInfo | null>("get_available_update"),
  checkForUpdates: (force: boolean) =>
    invoke<UpdateInfo | null>("check_for_updates", { force }),
  snoozeUpdate: () => invoke<void>("snooze_update"),
  ignoreUpdateVersion: (version: string) =>
    invoke<void>("ignore_update_version", { version }),
  resetIgnoredUpdate: () => invoke<void>("reset_ignored_update"),
  openReleaseUrl: (url: string) => invoke<void>("open_release_url", { url }),

  downloadAndShareLatestApk: () =>
    invoke<TempShareInfo>("download_and_share_latest_apk"),
  pickAndShareLocalApk: () =>
    invoke<TempShareInfo | null>("pick_and_share_local_apk"),
  stopTempApkServer: () => invoke<void>("stop_temp_apk_server"),

  setSpeedLimitMode: (mode: SpeedLimitMode) =>
    invoke<SpeedLimitMode>("set_speed_limit_mode", { mode }),

  applyWindowTheme: (theme: "light" | "dark") =>
    invoke<boolean>("apply_window_theme", { theme }),

  hideWindow: () => invoke<void>("hide_window"),
  quitApp: () => invoke<void>("quit_app"),
};
