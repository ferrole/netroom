/* netroom C ABI — 生成于 cbindgen，勿手改：cargo run -p netroom-ffi --example gen */

#ifndef NETROOM_H
#define NETROOM_H

#pragma once

#include <stdint.h>

/**
 * data 事件单帧上限（与 DATA 帧的 u16 长度上限一致）。
 */
#define NETROOM_MAX_DATA 65535

#define NETROOM_CODE_LEN 8

#define NETROOM_MSG_LEN 256

/**
 * 事件类型（[`NetroomEvent::kind`]）。
 */
enum EvKind
#if __STDC_VERSION__ >= 202311L
  : int32_t
#endif // __STDC_VERSION__ >= 202311L
 {
  Ready = 1,
  PeerJoined = 2,
  PeerLeft = 3,
  Data = 4,
  Closed = 5,
  Error = 6,
};
#if __STDC_VERSION__ >= 202311L
typedef enum EvKind EvKind;
#else
typedef int32_t EvKind;
#endif // __STDC_VERSION__ >= 202311L

/**
 * 引擎持有的会话句柄。指针经 FFI 传递；释放走 [`netroom_close`]。
 */
typedef struct NetroomHandle NetroomHandle;

/**
 * 与 C 侧布局对应的定长事件（FFI 安全：不含堆指针）。
 */
typedef struct NetroomEvent {
  int32_t kind;
  int32_t idx;
  char code[NETROOM_CODE_LEN];
  uint8_t channel;
  uint32_t len;
  uint8_t data[NETROOM_MAX_DATA];
  char msg[NETROOM_MSG_LEN];
} NetroomEvent;

/**
 * 建房（非阻塞）。返回句柄；失败也返回句柄，错误经 [`EvKind::Error`] 事件送达。
 *
 * # Safety
 * `server`/`app_id`/`version` 必须为合法 C 字符串或 NULL（token/meta 可 NULL）。
 */
struct NetroomHandle *netroom_host(const char *server,
                                   const char *token,
                                   const char *app_id,
                                   const char *version,
                                   const char *meta,
                                   int32_t max_players);

/**
 * 加入房间（非阻塞）。
 *
 * # Safety
 * 同 [`netroom_host`]；`code` 不可为 NULL。
 */
struct NetroomHandle *netroom_join(const char *server,
                                   const char *token,
                                   const char *code,
                                   const char *app_id,
                                   const char *version,
                                   const char *meta);

/**
 * 轮询一个事件。返回 1 = 有事件，0 = 无，-1 = 句柄/输出指针无效。
 *
 * # Safety
 * `handle` 须为 FFI 返回的句柄；`out` 指向调用方分配的 [`NetroomEvent`]。
 */
int32_t netroom_poll(struct NetroomHandle *handle, struct NetroomEvent *out);

/**
 * 广播 DATA（host 中继展开给其他成员）。
 *
 * # Safety
 * `data` 须指向至少 `len` 字节可读内存。
 */
void netroom_broadcast(struct NetroomHandle *handle,
                       uint8_t channel,
                       const uint8_t *data,
                       uint32_t len);

/**
 * 定向发送 DATA。
 *
 * # Safety
 * 同 [`netroom_broadcast`]。
 */
void netroom_send(struct NetroomHandle *handle,
                  int32_t target,
                  uint8_t channel,
                  const uint8_t *data,
                  uint32_t len);

/**
 * 自身 peer_idx；未知或句柄无效返回 -1。
 *
 * # Safety
 * `handle` 须为 FFI 返回的句柄（可为空，空则返回 -1），且在本次调用期间
 * 不得被其他线程释放或转移。
 */
int32_t netroom_idx(struct NetroomHandle *handle);

/**
 * 关闭房间（leave/close）并释放句柄。
 *
 * # Safety
 * `handle` 须为 FFI 返回的句柄，且不得重复释放。
 */
void netroom_close(struct NetroomHandle *handle);

#endif  /* NETROOM_H */
