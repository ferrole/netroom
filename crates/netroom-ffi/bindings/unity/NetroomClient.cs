// netroom Unity 绑定：P/Invoke + 每帧轮询分发（主线程回调）。
//
// 用法：把本文件与构建出的原生库（libnetroom_ffi.dylib / netroom_ffi.dll /
// libnetroom_ffi.so）放进 Assets，场景挂一个 NetroomClient，然后：
//
//   var net = GetComponent<NetroomClient>();
//   net.Ready += code => Debug.Log($"房间码 {code}");
//   net.DataReceived += (from, channel, data) => { /* 游戏逻辑 */ };
//   net.Host();                    // 或 net.Join("ABCDE");
//   net.Broadcast(channel, bytes); // 每帧状态同步
//
// 原生库命名（Unity 插件目录约定）：Assets/Plugins/<平台>/ 下放置对应平台
// 的库，DLL 名即 NETROOM_DLL 常量。

using System;
using System.Runtime.InteropServices;
using UnityEngine;

namespace Netroom
{
    public enum EvKind : int
    {
        Ready = 1,
        PeerJoined = 2,
        PeerLeft = 3,
        Data = 4,
        Closed = 5,
        Error = 6,
    }

    public static class NetroomNative
    {
        // 平台差异：Windows 为 netroom_ffi.dll，macOS/Linux 为 libnetroom_ffi
        // （DllImport 会自动补 lib 前缀与 .dylib/.so 后缀）。
        public const string LIB = "netroom_ffi";

        public const int MaxData = 65535;
        public const int CodeLen = 8;
        public const int MsgLen = 256;

        [DllImport(LIB, EntryPoint = "netroom_host", CallingConvention = CallingConvention.Cdecl)]
        public static extern IntPtr Host(
            [MarshalAs(UnmanagedType.LPStr)] string server,
            [MarshalAs(UnmanagedType.LPStr)] string token,
            [MarshalAs(UnmanagedType.LPStr)] string appId,
            [MarshalAs(UnmanagedType.LPStr)] string version,
            [MarshalAs(UnmanagedType.LPStr)] string meta,
            int maxPlayers);

        [DllImport(LIB, EntryPoint = "netroom_join", CallingConvention = CallingConvention.Cdecl)]
        public static extern IntPtr Join(
            [MarshalAs(UnmanagedType.LPStr)] string server,
            [MarshalAs(UnmanagedType.LPStr)] string token,
            [MarshalAs(UnmanagedType.LPStr)] string code,
            [MarshalAs(UnmanagedType.LPStr)] string appId,
            [MarshalAs(UnmanagedType.LPStr)] string version,
            [MarshalAs(UnmanagedType.LPStr)] string meta);

        [DllImport(LIB, EntryPoint = "netroom_poll", CallingConvention = CallingConvention.Cdecl)]
        public static extern int Poll(IntPtr handle, ref NetroomEvent ev);

        [DllImport(LIB, EntryPoint = "netroom_broadcast", CallingConvention = CallingConvention.Cdecl)]
        public static extern void Broadcast(IntPtr handle, byte channel, byte[] data, uint len);

        [DllImport(LIB, EntryPoint = "netroom_send", CallingConvention = CallingConvention.Cdecl)]
        public static extern void Send(IntPtr handle, int target, byte channel, byte[] data, uint len);

        [DllImport(LIB, EntryPoint = "netroom_idx", CallingConvention = CallingConvention.Cdecl)]
        public static extern int Idx(IntPtr handle);

        [DllImport(LIB, EntryPoint = "netroom_close", CallingConvention = CallingConvention.Cdecl)]
        public static extern void Close(IntPtr handle);
    }

    [StructLayout(LayoutKind.Sequential)]
    public unsafe struct NetroomEvent
    {
        public int Kind;
        public int Idx;
        public fixed byte Code[8];
        public byte Channel;
        public uint Len;
        public fixed byte Data[65535];
        public fixed byte Msg[256];

        public string CodeStr
        {
            get { fixed (byte* p = Code) { return ReadString(p, 8); } }
        }

        public string MsgStr
        {
            get { fixed (byte* p = Msg) { return ReadString(p, 256); } }
        }

        public byte[] Payload()
        {
            var buf = new byte[Len];
            fixed (byte* p = Data)
            {
                for (uint i = 0; i < Len; i++) buf[i] = p[i];
            }
            return buf;
        }

        private static string ReadString(byte* p, int max)
        {
            int n = 0;
            while (n < max && p[n] != 0) n++;
            return System.Text.Encoding.ASCII.GetString(p, n);
        }
    }

    /// 挂在场景里的联机客户端：Update 每帧轮询原生事件并在主线程分发。
    public sealed class NetroomClient : MonoBehaviour
    {
        [Header("信令服务器（netroom-server 的地址）")]
        public string server = "http://127.0.0.1:38198";
        public string appId = "mygame";
        public string version = "1.0";
        public string token = "";

        public event Action<int> OnReady;          // 自身 peer_idx
        public event Action<string> OnRoomCode;    // host：房间码
        public event Action<int> OnPeerJoined;
        public event Action<int> OnPeerLeft;
        public event Action<int, byte, byte[]> OnData; // from, channel, payload
        public event Action OnClosed;
        public event Action<string> OnError;

        IntPtr _handle = IntPtr.Zero;
        NetroomEvent _ev;
        string _pendingJoinCode;

        public int SelfIdx => NetroomNative.Idx(_handle);
        public bool IsConnected => _handle != IntPtr.Zero;

        public void Host()
        {
            if (IsConnected) return;
            _handle = NetroomNative.Host(server, NullIfEmpty(token), appId, version, null, 0);
        }

        public void Join(string code)
        {
            if (IsConnected) return;
            _handle = NetroomNative.Join(server, NullIfEmpty(token), code, appId, version, null);
        }

        /// 延迟加入：等 Ready 之外先记录房间码的场景不适用——
        /// 直接把 UI 输入的房间码传进来即可。
        public void JoinLater(string code) => _pendingJoinCode = code;

        public void Broadcast(byte channel, byte[] data) =>
            NetroomNative.Broadcast(_handle, channel, data, (uint)data.Length);

        public void Send(int target, byte channel, byte[] data) =>
            NetroomNative.Send(_handle, target, channel, data, (uint)data.Length);

        static string NullIfEmpty(string s) => string.IsNullOrEmpty(s) ? null : s;

        void Update()
        {
            if (_handle == IntPtr.Zero)
            {
                if (_pendingJoinCode != null) { Join(_pendingJoinCode); _pendingJoinCode = null; }
                return;
            }

            while (NetroomNative.Poll(_handle, ref _ev) == 1)
            {
                switch ((EvKind)_ev.Kind)
                {
                    case EvKind.Ready:
                        OnReady?.Invoke(_ev.Idx);
                        var code = _ev.CodeStr;
                        if (!string.IsNullOrEmpty(code)) OnRoomCode?.Invoke(code);
                        break;
                    case EvKind.PeerJoined: OnPeerJoined?.Invoke(_ev.Idx); break;
                    case EvKind.PeerLeft: OnPeerLeft?.Invoke(_ev.Idx); break;
                    case EvKind.Data: OnData?.Invoke(_ev.Idx, _ev.Channel, _ev.Payload()); break;
                    case EvKind.Closed: OnClosed?.Invoke(); break;
                    case EvKind.Error: OnError?.Invoke(_ev.MsgStr); break;
                }
            }
        }

        void OnDestroy()
        {
            if (_handle != IntPtr.Zero)
            {
                NetroomNative.Close(_handle);
                _handle = IntPtr.Zero;
            }
        }
    }
}
