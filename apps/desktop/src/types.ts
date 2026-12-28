export type DeviceKind = "windows" | "android" | "linux" | "mac_os" | "other";
export type ReceivePolicy = "ask" | "auto" | "reject";
export type ReceiveDestination = "default" | "agent_inbox";
export type TransferSource = "user" | "mcp";

export interface LocalNodeStatus {
  device_id: string;
  device_name: string;
  short_fingerprint: string;
  listen_port: number;
  candidate_ips: string[];
  receive_root: string;
  agent_inbox_path: string;
  config_root: string;
  storage_error: string | null;
  volume_free_bytes: number;
  volume_total_bytes: number;
  watermark_bytes: number;
  reclaimable_orphan_bytes: number;
  alternate_drive_root: string | null;
  alternate_drive_free_bytes: number | null;
  mcp_url: string | null;
  mcp_running: boolean;
  mcp_config_path: string;
  firewall_command: string;
  auto_start_enabled: boolean;
  context_menu_enabled: boolean;
  stealth_mode: boolean;
  history_retention_days: number;
  whitelist: string[];
}

export interface PairedDeviceView {
  device_id: string;
  alias: string;
  device_kind: DeviceKind;
  short_fingerprint: string;
  online: boolean;
  mcp_active: boolean;
  last_addr: string | null;
  last_seen_unix: number;
  receive_policy: ReceivePolicy;
  agent_send_allowed: boolean;
}

export interface TransferRowView {
  id: string;
  peer_device_id: string;
  peer_alias: string;
  direction: "send" | "recv";
  file_name: string;
  final_path: string | null;
  bytes_done: number;
  bytes_total: number | null;
  speed_bps: number;
  eta_secs: number | null;
  status: "in_progress" | "completed" | "failed" | "cancelled";
  source: TransferSource;
  destination: ReceiveDestination;
  error: string | null;
  created_at_unix: number;
}

export interface QrTicketView {
  uri: string;
  candidate_ips: string[];
  port: number;
  expires_at_unix: number;
  duration_secs: number;
}

export interface AuditLogView {
  id: string;
  ts_unix: number;
  client_label: string;
  tool_name: string;
  target_device: string | null;
  path_or_item: string | null;
  decision: string;
  outcome: string;
}

export interface McpConfirmPayload {
  request_id: string;
  canonical_path: string;
  size_bytes: number;
  target_alias: string;
  destination: string;
  timeout_secs: number;
}

export interface SasConfirmPayload {
  request_id: string;
  sas_code: string;
  peer_label: string;
  timeout_secs: number;
}

export interface ToastState {
  mode: "idle" | "pick" | "progress";
  pending_paths: string[];
  summary_label: string;
  summary_count: number;
  summary_bytes: number;
  summary_size_capped: boolean;
  error: string | null;
  transfers: TransferRowView[];
}
