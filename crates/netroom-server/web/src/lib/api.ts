// 管理后台 API 客户端：管理密码存 localStorage，以 Bearer 头发送。

const PASS_KEY = "netroom_admin_pass";

export function getToken(): string {
  return localStorage.getItem(PASS_KEY) ?? "";
}

export function setToken(token: string) {
  if (token) localStorage.setItem(PASS_KEY, token);
  else localStorage.removeItem(PASS_KEY);
}

export class UnauthorizedError extends Error {
  constructor() {
    super("需要管理 token");
  }
}

async function request(path: string, init?: RequestInit): Promise<unknown> {
  const token = getToken();
  const resp = await fetch(path, {
    ...init,
    headers: {
      ...(init?.headers ?? {}),
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
    },
  });
  if (resp.status === 401) throw new UnauthorizedError();
  if (!resp.ok) {
    const text = await resp.text().catch(() => "");
    throw new Error(text || `HTTP ${resp.status}`);
  }
  return resp.json();
}

export interface MemberEntry {
  idx: number;
  meta?: string;
  node_id: string;
  last_seen_secs_ago: number;
}

export interface RoomEntry {
  code: string;
  app_id: string;
  version: string;
  listed: boolean;
  max_players?: number;
  players: number;
  created_secs_ago: number;
  members: MemberEntry[];
}

export interface Overview {
  config: {
    port: number;
    room_limit: number;
    ttl_secs: number;
    has_token: boolean;
    has_admin_password: boolean;
    allow_apps: string[];
    bans_file?: string | null;
  };
  metrics: {
    rooms_created: number;
    joins_total: number;
    leaves_total: number;
    rejected_total: number;
    requests_total: number;
  };
  rooms: RoomEntry[];
  bans: string[];
  tokens: { token: string; label: string }[];
}

export function fetchOverview(): Promise<Overview> {
  return request("/admin/api/overview") as Promise<Overview>;
}

export function kickRoom(code: string): Promise<{ ok: boolean }> {
  return request(`/admin/api/rooms/${code}`, { method: "DELETE" }) as Promise<{
    ok: boolean;
  }>;
}

export function banIp(ip: string): Promise<{ ok: boolean; bans: string[] }> {
  return request("/admin/api/bans", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ip }),
  }) as Promise<{ ok: boolean; bans: string[] }>;
}

export function unbanIp(ip: string): Promise<{ ok: boolean; bans: string[] }> {
  return request(`/admin/api/bans/${ip}`, {
    method: "DELETE",
  }) as Promise<{ ok: boolean; bans: string[] }>;
}

export function issueToken(
  label: string,
): Promise<{ ok: boolean; token: string }> {
  return request("/admin/api/tokens", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ label }),
  }) as Promise<{ ok: boolean; token: string }>;
}

export function revokeToken(token: string): Promise<{ ok: boolean }> {
  return request(`/admin/api/tokens/${token}`, {
    method: "DELETE",
  }) as Promise<{ ok: boolean }>;
}
