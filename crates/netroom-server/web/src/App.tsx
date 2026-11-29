import { useCallback, useEffect, useState } from "react";
import { toast } from "sonner";
import {
  AlertCircle,
  DoorOpen,
  KeyRound,
  Moon,
  RefreshCw,
  ServerCog,
  ShieldBan,
  Sun,
  Users,
  UserPlus,
  Wifi,
  WifiOff,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { Toaster } from "@/components/toaster";
import {
  fetchOverview,
  getToken,
  setToken,
  kickRoom,
  banIp,
  unbanIp,
  issueToken,
  revokeToken,
  UnauthorizedError,
  type Overview,
  type RoomEntry,
} from "@/lib/api";

function secsAgo(s: number): string {
  if (s < 5) return "刚刚";
  if (s < 60) return `${s}s 前`;
  if (s < 3600) return `${Math.floor(s / 60)} 分钟前`;
  return `${Math.floor(s / 3600)} 小时前`;
}

/**
 * 成员的 node_id 通常是 iroh NodeAddr 的 JSON（id + relay/直连地址列表），
 * 原样展示又长又乱——解析成「短 ID · relay 区 · 直连地址数」一行摘要 +
 * IP 明细（剥掉端口，去重，供一键拉黑），完整 JSON 折叠可查。
 * 非 JSON（自定义字符串）原样显示。
 */
function describeNode(node_id: string): {
  short: string;
  ips: string[];
  detail?: string;
} {
  try {
    const obj = JSON.parse(node_id) as {
      id?: string;
      addrs?: Record<string, unknown>[];
    };
    if (obj && typeof obj.id === "string") {
      const addrs = Array.isArray(obj.addrs) ? obj.addrs : [];
      const relay = addrs.find((a) => typeof a.Relay === "string")?.Relay as
        | string
        | undefined;
      const relayName = relay
        ?.replace(/^https?:\/\//, "")
        .replace(/\.$/, "")
        .split(".")[0];
      // "1.2.3.4:5678" / "[IPv6]:port" → 裸 IP（拉黑按 IP，不带端口）。
      const ips = [
        ...new Set(
          addrs
            .filter((a) => typeof a.Ip === "string")
            .map((a) => a.Ip as string)
            .map((s) => {
              const i = s.lastIndexOf("]:");
              if (i !== -1) return s.slice(1, i); // [IPv6]:port
              const j = s.lastIndexOf(":");
              return j > s.lastIndexOf("]") ? s.slice(0, j) : s;
            }),
        ),
      ];
      const short = [
        `${obj.id.slice(0, 8)}…${obj.id.slice(-6)}`,
        relayName ? `relay ${relayName}` : null,
        ips.length > 0 ? `${ips.length} 个直连地址` : null,
      ]
        .filter(Boolean)
        .join(" · ");
      return {
        short,
        ips,
        detail: JSON.stringify(obj, null, 2),
      };
    }
  } catch {
    // 非 JSON，原样显示。
  }
  return { short: node_id, ips: [] };
}

/** 统计卡片行。icon 用彩色软底圆角块，数值 tabular-nums。 */
function StatCard(props: {
  icon: React.ReactNode;
  iconClass: string;
  label: string;
  value: number | string;
  hint?: string;
}) {
  return (
    <Card className="transition-shadow hover:shadow-md">
      <CardHeader className="flex flex-row items-center justify-between space-y-0 pb-2">
        <CardTitle className="text-sm font-medium text-muted-foreground">
          {props.label}
        </CardTitle>
        <span
          className={`flex h-8 w-8 items-center justify-center rounded-lg ${props.iconClass}`}
        >
          {props.icon}
        </span>
      </CardHeader>
      <CardContent>
        <div className="text-3xl font-semibold tabular-nums leading-none">
          {props.value}
        </div>
        {props.hint && (
          <p className="mt-1.5 text-xs text-muted-foreground">{props.hint}</p>
        )}
      </CardContent>
    </Card>
  );
}

/** 密码门禁：401 时要求输入管理密码（存 localStorage 后重试）。 */
function TokenGate({ onSubmit }: { onSubmit: (t: string) => void }) {
  const [value, setValue] = useState("");
  return (
    <div className="mx-auto mt-28 max-w-sm">
      <Card className="border-border/60 shadow-lg">
        <CardHeader className="items-center pb-2 text-center">
          <span className="mx-auto mb-2 flex h-12 w-12 items-center justify-center rounded-2xl bg-primary/10 text-primary">
            <KeyRound className="h-6 w-6" />
          </span>
          <CardTitle className="text-lg">需要管理密码</CardTitle>
          <p className="pt-1 text-sm text-muted-foreground">
            本服务器设置了管理密码（配置文件{" "}
            <code className="rounded bg-muted px-1">admin_password</code> 或{" "}
            <code className="rounded bg-muted px-1">--admin-password</code>），
            请输入以继续。
          </p>
        </CardHeader>
        <CardContent className="flex gap-2">
          <Input
            type="password"
            placeholder="管理密码"
            className="h-9"
            value={value}
            onChange={(e) => setValue(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && onSubmit(value)}
          />
          <Button onClick={() => onSubmit(value)}>进入</Button>
        </CardContent>
      </Card>
    </div>
  );
}

/** 房间成员明细（展开行）：节点摘要 + IP 列表（一键拉黑）。 */
function MemberRows({
  room,
  canWrite,
  onBan,
}: {
  room: RoomEntry;
  canWrite: boolean;
  onBan: (ip: string) => void;
}) {
  const [banPending, setBanPending] = useState<string | null>(null);
  return (
    <TableRow className="bg-muted/30 hover:bg-muted/30">
      <TableCell colSpan={6} className="py-3">
        <div className="space-y-2 pl-8 text-xs text-muted-foreground">
          {room.members.map((m) => {
            const node = describeNode(m.node_id);
            return (
              <div
                key={m.idx}
                className="flex flex-wrap items-center gap-x-3 gap-y-1.5 rounded-lg border border-border/50 bg-background/60 px-3 py-2"
              >
                <span className="inline-flex items-center gap-1.5 font-mono font-semibold text-foreground">
                  <span className="text-muted-foreground/60">#{m.idx}</span>
                  {m.idx === 0 && (
                    <Badge className="h-4 rounded px-1.5 text-[10px] font-semibold text-amber-600 dark:text-amber-400">
                      host
                    </Badge>
                  )}
                </span>
                <span className="font-mono">{node.short}</span>
                <span className="tabular-nums">
                  心跳 {secsAgo(m.last_seen_secs_ago)}
                </span>
                {m.meta && (
                  <Badge variant="outline" className="font-normal">
                    {m.meta}
                  </Badge>
                )}
                {node.ips.length > 0 && (
                  <span className="flex flex-wrap items-center gap-1.5">
                    {node.ips.map((ip) => (
                      <span
                        key={ip}
                        className="inline-flex items-center gap-1 rounded-md border border-border/60 bg-muted/50 py-0.5 pl-1.5 pr-0.5 font-mono text-[11px]"
                      >
                        {ip}
                        <button
                          className="rounded px-1 py-px text-[11px] font-medium text-destructive/80 transition-colors hover:bg-destructive/10 hover:text-destructive disabled:pointer-events-none disabled:opacity-40"
                          disabled={!canWrite}
                          title={
                            canWrite
                              ? `拉黑 ${ip}（该 IP 后续信令请求全部 403）`
                              : "只读模式：未设置管理密码"
                          }
                          onClick={() => setBanPending(ip)}
                        >
                          拉黑
                        </button>
                      </span>
                    ))}
                  </span>
                )}
                {node.detail && (
                  <details className="w-full">
                    <summary className="cursor-pointer select-none text-[11px] hover:text-foreground">
                      节点地址详情
                    </summary>
                    <pre className="mt-1.5 overflow-x-auto rounded-lg border border-border/50 bg-muted/40 p-2.5 font-mono text-[10px] leading-relaxed">
                      {node.detail}
                    </pre>
                  </details>
                )}
              </div>
            );
          })}
        </div>
      </TableCell>
      <ConfirmDialog
        open={banPending != null}
        onOpenChange={(o) => !o && setBanPending(null)}
        title="拉黑 IP"
        description={`该 IP 的所有信令请求将被直接拒绝（403），且立即生效。确认拉黑 ${banPending ?? ""} 吗？`}
        confirmText="拉黑"
        onConfirm={() => banPending && onBan(banPending)}
      />
    </TableRow>
  );
}

/** 单个房间行：主体 + 可展开成员。 */
function RoomRow({
  room,
  canWrite,
  onKick,
  onBan,
}: {
  room: RoomEntry;
  canWrite: boolean;
  onKick: (code: string) => void;
  onBan: (ip: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [kickOpen, setKickOpen] = useState(false);
  const full = room.max_players != null && room.players >= room.max_players;
  return (
    <>
      <TableRow className={open ? "bg-muted/20" : undefined}>
        <TableCell>
          <span className="inline-flex items-center rounded-md bg-primary/10 px-2.5 py-1 font-mono text-sm font-bold tracking-[0.15em] text-primary">
            {room.code}
          </span>
        </TableCell>
        <TableCell>
          <div className="font-medium">{room.app_id}</div>
          <div className="text-xs text-muted-foreground">v{room.version}</div>
        </TableCell>
        <TableCell>
          <span
            className={`inline-flex items-center gap-1.5 tabular-nums ${
              full ? "font-semibold text-destructive" : ""
            }`}
          >
            {room.players}
            {room.max_players ? (
              <span className="text-muted-foreground">/ {room.max_players}</span>
            ) : (
              <span className="text-xs text-muted-foreground">（不限）</span>
            )}
          </span>
        </TableCell>
        <TableCell>
          {room.listed ? (
            <Badge className="border-transparent bg-emerald-500/15 text-emerald-600 hover:bg-emerald-500/25 dark:text-emerald-400">
              公开
            </Badge>
          ) : (
            <Badge variant="outline" className="text-muted-foreground">
              私有
            </Badge>
          )}
        </TableCell>
        <TableCell className="tabular-nums text-muted-foreground">
          {secsAgo(room.created_secs_ago)}
        </TableCell>
        <TableCell className="text-right">
          <div className="flex justify-end gap-1">
            <Button variant="ghost" size="sm" onClick={() => setOpen((v) => !v)}>
              {room.players} 名成员
              <span
                className={`ml-1 inline-block transition-transform ${
                  open ? "rotate-90" : ""
                }`}
              >
                ›
              </span>
            </Button>
            <Button
              variant="destructive"
              size="sm"
              disabled={!canWrite}
              title={canWrite ? undefined : "只读模式：未设置管理密码"}
              onClick={() => setKickOpen(true)}
            >
              <DoorOpen className="mr-1 h-4 w-4" />
              解散
            </Button>
          </div>
        </TableCell>
      </TableRow>
      {open && <MemberRows room={room} canWrite={canWrite} onBan={onBan} />}
      <ConfirmDialog
        open={kickOpen}
        onOpenChange={setKickOpen}
        title={`解散房间 ${room.code}`}
        description={`房间内 ${room.players} 名成员将全部断开信令（数据面 P2P 连接不受影响）。此操作立即生效。`}
        confirmText="解散"
        onConfirm={() => onKick(room.code)}
      />
    </>
  );
}

/** IP 黑名单卡片：添加 + 列表移除。命中 IP 的信令请求直接 403。 */
function BanCard({
  bans,
  bansFile,
  canWrite,
  onChanged,
}: {
  bans: string[];
  bansFile?: string | null;
  canWrite: boolean;
  onChanged: () => void;
}) {
  const [input, setInput] = useState("");
  const add = async () => {
    const ip = input.trim();
    if (!ip) return;
    try {
      await banIp(ip);
      setInput("");
      onChanged();
      toast.success(`${ip} 已拉黑`);
    } catch (e) {
      toast.error((e as Error).message);
    }
  };
  return (
    <Card className="h-full">
      <CardHeader className="space-y-1 border-b pb-4">
        <CardTitle className="flex items-center gap-2 text-base">
          <span className="flex h-7 w-7 items-center justify-center rounded-lg bg-destructive/10 text-destructive">
            <ShieldBan className="h-4 w-4" />
          </span>
          IP 黑名单
        </CardTitle>
        <p className="text-xs text-muted-foreground">
          命中 IP 的所有信令请求直接 403（带有效 token / 管理密码的请求豁免）。
          {bansFile ? `已持久化到 ${bansFile}。` : "未持久化，重启后清空。"}
        </p>
      </CardHeader>
      <CardContent className="space-y-3 pt-4">
        <div className="flex gap-2">
          <Input
            placeholder={canWrite ? "例如 192.168.1.100" : "只读模式：未设置管理密码"}
            className="font-mono"
            disabled={!canWrite}
            value={input}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void add()}
          />
          <Button
            variant="outline"
            disabled={!canWrite}
            className="shrink-0"
            onClick={() => void add()}
          >
            拉黑
          </Button>
        </div>
        {bans.length === 0 ? (
          <p className="rounded-lg border border-dashed py-4 text-center text-sm text-muted-foreground">
            黑名单为空。
          </p>
        ) : (
          <div className="flex flex-wrap gap-2">
            {bans.map((ip) => (
              <span
                key={ip}
                className="inline-flex items-center gap-1 rounded-md border border-destructive/30 bg-destructive/10 py-1 pl-2.5 pr-1 font-mono text-sm text-destructive"
              >
                {ip}
                <button
                  className="rounded px-1.5 py-0.5 text-xs hover:bg-destructive/20 disabled:pointer-events-none disabled:opacity-40"
                  disabled={!canWrite}
                  aria-label={`解除拉黑 ${ip}`}
                  onClick={async () => {
                    try {
                      await unbanIp(ip);
                      onChanged();
                      toast.success(`${ip} 已解除拉黑`);
                    } catch (e) {
                      toast.error((e as Error).message);
                    }
                  }}
                >
                  ✕
                </button>
              </span>
            ))}
          </div>
        )}
      </CardContent>
    </Card>
  );
}

/** 客户端令牌分发卡片：签发（带备注）/ 复制 / 吊销。 */
function TokensCard({
  tokens,
  canWrite,
  onChanged,
}: {
  tokens: { token: string; label: string }[];
  canWrite: boolean;
  onChanged: () => void;
}) {
  const [label, setLabel] = useState("");
  const [revokePending, setRevokePending] = useState<string | null>(null);
  const issue = async () => {
    try {
      const r = await issueToken(label.trim());
      await navigator.clipboard?.writeText(r.token).catch(() => {});
      setLabel("");
      onChanged();
      toast.success("令牌已签发并复制到剪贴板");
    } catch (e) {
      toast.error((e as Error).message);
    }
  };
  return (
    <Card className="h-full">
      <CardHeader className="space-y-1 border-b pb-4">
        <CardTitle className="flex items-center gap-2 text-base">
          <span className="flex h-7 w-7 items-center justify-center rounded-lg bg-primary/10 text-primary">
            <KeyRound className="h-4 w-4" />
          </span>
          客户端令牌分发
        </CardTitle>
        <p className="text-xs text-muted-foreground">
          签发给玩家，联机时填进「令牌」框过信令鉴权（签发后自动复制到剪贴板）。
        </p>
      </CardHeader>
      <CardContent className="space-y-3 pt-4">
        <div className="flex gap-2">
          <Input
            placeholder={canWrite ? "备注（发给谁，可选）" : "只读模式：未设置管理密码"}
            disabled={!canWrite}
            value={label}
            onChange={(e) => setLabel(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void issue()}
          />
          <Button
            variant="outline"
            disabled={!canWrite}
            className="shrink-0"
            onClick={() => void issue()}
          >
            签发令牌
          </Button>
        </div>
        {tokens.length === 0 ? (
          <p className="rounded-lg border border-dashed py-4 text-center text-sm text-muted-foreground">
            还没有任何令牌。
          </p>
        ) : (
          <div className="space-y-1.5">
            {tokens.map((t) => (
              <div
                key={t.token}
                className="group flex items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-sm transition-colors hover:bg-muted/40"
              >
                <div className="flex min-w-0 items-center gap-2">
                  <code className="truncate font-mono text-xs text-muted-foreground">
                    {t.token}
                  </code>
                  {t.label && (
                    <Badge variant="secondary" className="shrink-0 font-normal">
                      {t.label}
                    </Badge>
                  )}
                </div>
                <div className="flex shrink-0 gap-0.5 opacity-60 transition-opacity group-hover:opacity-100">
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2 text-xs"
                    onClick={() => {
                      void navigator.clipboard?.writeText(t.token);
                      toast.success("已复制到剪贴板");
                    }}
                    title="复制令牌"
                  >
                    复制
                  </Button>
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2 text-xs text-destructive/80 hover:text-destructive"
                    disabled={!canWrite}
                    onClick={() => setRevokePending(t.token)}
                  >
                    吊销
                  </Button>
                </div>
              </div>
            ))}
          </div>
        )}
      </CardContent>
      <ConfirmDialog
        open={revokePending != null}
        onOpenChange={(o) => !o && setRevokePending(null)}
        title="吊销令牌"
        description={`持有该令牌的玩家将无法再连接本服务器。确认吊销 ${revokePending?.slice(0, 8) ?? ""}… 吗？`}
        confirmText="吊销"
        onConfirm={async () => {
          if (!revokePending) return;
          try {
            await revokeToken(revokePending);
            onChanged();
            toast.success("令牌已吊销");
          } catch (e) {
            toast.error((e as Error).message);
          }
        }}
      />
    </Card>
  );
}

export default function App() {
  const [data, setData] = useState<Overview | null>(null);
  const [error, setError] = useState<Error | null>(null);
  const [needToken, setNeedToken] = useState(false);
  const [autoRefresh, setAutoRefresh] = useState(true);
  const [loading, setLoading] = useState(false);
  const [dark, setDark] = useState(() => {
    const saved = localStorage.getItem("netroom_theme");
    if (saved) return saved === "dark";
    return window.matchMedia("(prefers-color-scheme: dark)").matches;
  });

  useEffect(() => {
    document.documentElement.classList.toggle("dark", dark);
    localStorage.setItem("netroom_theme", dark ? "dark" : "light");
  }, [dark]);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      setData(await fetchOverview());
      setError(null);
    } catch (e) {
      if (e instanceof UnauthorizedError) setNeedToken(true);
      else setError(e as Error);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (!autoRefresh) return;
    const t = setInterval(() => void refresh(), 5000);
    return () => clearInterval(t);
  }, [autoRefresh, refresh]);

  const submitToken = (t: string) => {
    setToken(t);
    setNeedToken(false);
    void refresh();
  };

  const kick = async (code: string) => {
    try {
      await kickRoom(code);
      await refresh();
      toast.success(`房间 ${code} 已解散`);
    } catch (e) {
      toast.error((e as Error).message);
    }
  };

  const ban = async (ip: string) => {
    try {
      await banIp(ip);
      await refresh();
      toast.success(`${ip} 已拉黑`);
    } catch (e) {
      toast.error((e as Error).message);
    }
  };

  if (needToken) return <TokenGate onSubmit={submitToken} />;

  const rooms = data?.rooms ?? [];
  const players = rooms.reduce((n, r) => n + r.players, 0);
  const canWrite = data?.config.has_admin_password ?? false;

  return (
    <div className="min-h-screen bg-gradient-to-b from-background via-background to-muted/30">
      <Toaster dark={dark} />
      <div className="mx-auto max-w-5xl px-4 py-8">
        <header className="mb-8 flex flex-wrap items-center justify-between gap-4">
          <div className="flex items-center gap-3">
            <span className="flex h-11 w-11 items-center justify-center rounded-2xl bg-primary text-primary-foreground shadow-sm">
              <ServerCog className="h-6 w-6" />
            </span>
            <div>
              <h1 className="text-xl font-bold tracking-tight">
                netroom 管理后台
              </h1>
              <p className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
                <span>
                  房间上限 {data?.config.room_limit ?? "—"} · 心跳 TTL{" "}
                  {data?.config.ttl_secs ?? "—"}s
                </span>
                {data?.config.has_token && (
                  <Badge variant="outline" className="gap-1 font-normal">
                    <KeyRound className="h-3 w-3" />
                    信令鉴权
                  </Badge>
                )}
                {data &&
                  (canWrite ? (
                    <Badge className="border-transparent bg-emerald-500/15 text-emerald-600 hover:bg-emerald-500/25 dark:text-emerald-400">
                      管理密码已设置
                    </Badge>
                  ) : (
                    <Badge variant="outline" className="text-muted-foreground">
                      只读模式
                    </Badge>
                  ))}
                {data != null && data.config.allow_apps.length > 0 && (
                  <Badge variant="outline" className="font-normal">
                    白名单 {data.config.allow_apps.length} 个 app
                  </Badge>
                )}
              </p>
            </div>
          </div>
          <div className="flex items-center gap-3">
            <Button
              variant="ghost"
              size="icon"
              aria-label="切换深浅色"
              onClick={() => setDark((v) => !v)}
            >
              {dark ? (
                <Sun className="h-5 w-5" />
              ) : (
                <Moon className="h-5 w-5" />
              )}
            </Button>
            <label className="flex items-center gap-2 text-sm text-muted-foreground">
              自动刷新
              <Switch
                checked={autoRefresh}
                onCheckedChange={setAutoRefresh}
                aria-label="自动刷新"
              />
            </label>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void refresh()}
              disabled={loading}
            >
              <RefreshCw
                className={`mr-1 h-4 w-4 ${loading ? "animate-spin" : ""}`}
              />
              刷新
            </Button>
          </div>
        </header>

        {error && (
          <div className="mb-6 flex items-center gap-2.5 rounded-xl border border-destructive/40 bg-destructive/10 px-4 py-3 text-sm text-destructive">
            <AlertCircle className="h-4 w-4 shrink-0" />
            {error.message}
          </div>
        )}

        <div className="mb-6 grid grid-cols-2 gap-4 lg:grid-cols-4">
          <StatCard
            icon={<Wifi className="h-4 w-4 text-sky-500" />}
            iconClass="bg-sky-500/10"
            label="当前房间"
            value={rooms.length}
          />
          <StatCard
            icon={<Users className="h-4 w-4 text-emerald-500" />}
            iconClass="bg-emerald-500/10"
            label="当前玩家"
            value={players}
          />
          <StatCard
            icon={<UserPlus className="h-4 w-4 text-violet-500" />}
            iconClass="bg-violet-500/10"
            label="累计建房"
            value={data?.metrics.rooms_created ?? 0}
            hint={`加入 ${data?.metrics.joins_total ?? 0} · 离开 ${data?.metrics.leaves_total ?? 0}`}
          />
          <StatCard
            icon={<ShieldBan className="h-4 w-4 text-amber-500" />}
            iconClass="bg-amber-500/10"
            label="累计拒绝"
            value={data?.metrics.rejected_total ?? 0}
            hint="版本不符 / 满员 / 限流 / 黑名单"
          />
        </div>

        <Card>
          <CardContent className="p-0">
            <Table>
              <TableHeader>
                <TableRow className="hover:bg-transparent">
                  <TableHead className="w-28">房间码</TableHead>
                  <TableHead>应用 / 版本</TableHead>
                  <TableHead className="w-24">玩家</TableHead>
                  <TableHead className="w-16">可见性</TableHead>
                  <TableHead className="w-28">创建于</TableHead>
                  <TableHead className="w-44 text-right">操作</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {rooms.length === 0 ? (
                  <TableRow className="hover:bg-transparent">
                    <TableCell colSpan={6} className="py-14">
                      <div className="flex flex-col items-center gap-2 text-muted-foreground">
                        <WifiOff className="h-8 w-8 opacity-40" />
                        <p className="text-sm">
                          暂无房间 —— 有 host 建房后会出现在这里
                        </p>
                      </div>
                    </TableCell>
                  </TableRow>
                ) : (
                  rooms.map((r) => (
                    <RoomRow
                      key={r.code}
                      room={r}
                      canWrite={canWrite}
                      onKick={kick}
                      onBan={ban}
                    />
                  ))
                )}
              </TableBody>
            </Table>
          </CardContent>
        </Card>

        <div className="mt-6 grid gap-6 lg:grid-cols-2">
          <BanCard
            bans={data?.bans ?? []}
            bansFile={data?.config.bans_file}
            canWrite={canWrite}
            onChanged={() => void refresh()}
          />
          <TokensCard
            tokens={data?.tokens ?? []}
            canWrite={canWrite}
            onChanged={() => void refresh()}
          />
        </div>

        <footer className="mt-8 flex items-center justify-center gap-3 text-xs text-muted-foreground">
          <span>数据面为 iroh P2P 直连，本服务器只做信令</span>
          <span className="text-border">·</span>
          {getToken() ? (
            <button
              className="underline decoration-border underline-offset-2 hover:text-foreground"
              onClick={() => {
                setToken("");
                location.reload();
              }}
            >
              清除本机密码
            </button>
          ) : (
            <span>密码仅存本机</span>
          )}
        </footer>
      </div>
    </div>
  );
}
