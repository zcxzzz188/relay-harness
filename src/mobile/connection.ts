import { interruptedNotice, type DesktopMeta } from "./protocol";

export type Connection = {
  state: string; paired: boolean; code?: string; retry_after?: number;
  meta?: DesktopMeta;
};
export const messages: Record<string, string> = {
  disconnected: "已断开，配对已保留。重新连接后恢复同步和通知。",
  unauthorized: "连接授权已过期，请重新连接。", missing: "记录已变化，请刷新重试。",
  oversize: "内容过长，请缩短后再试。",
  unpaired: "在桌面设置中开启手机访问，生成二维码后扫码。",
  paired: "配对成功，正在连接桌面端。", busy: "正在连接…",
  scanning: "请扫码，在桌面核对确认码后批准。",
  relay_connect: "正在连接中继。", desktop_contact: "正在联系桌面。", desktop_verify: "正在验证桌面身份。",
  remote_check: "桌面已收到，请核对两端确认码。", activation: "正在核实授权并激活设备。",
  approval_pending: "确认码已到期，正在核实桌面是否已批准。",
  verify_later: "等待核实。请重新连接，或在桌面核实后重新扫码。",
  desktop_offline: "桌面离线，请确认电脑运行和联网。", route_missing: "连接授权不可用，请在桌面核实。",
  relay_error: "中继连接失败，请检查网络和中继配置。",
  relay_connect_timeout: "连接中继超时，请重试。", desktop_contact_timeout: "联系桌面超时，请重试。",
  desktop_verify_timeout: "验证桌面身份或等待桌面收件超时，请重试。",
  offline: "连接中断，正在重试。请检查桌面和网络连接。",
  camera: "未获相机权限。请允许使用相机后再次扫码。",
  local: "未获局域网访问权限。请在系统设置中允许访问后重试。",
  invalid: "连接信息无效，请使用桌面端生成的配对码。",
  expired: "二维码已过期，请重新生成。", cancelled: "已取消扫码。",
  denied: "配对码无效或桌面拒绝了配对，请重新扫码。",
  interrupted: interruptedNotice(false),
  scan_interrupted: interruptedNotice(true),
  certificate: "证书校验失败。连接已停止，请在桌面核实后重新配对。",
  forbidden: "没有访问权限，请在桌面核实授权。",
  limited: "请求过于频繁，请稍后再试。",
  revoked: "设备授权已失效，请重新配对。",
  rejected: "桌面未接受请求。", storage: "无法读取或保存设备授权，请重新配对。",
  incompatible: "两端协议主版本不兼容，请更新后重新连接。",
  update: "已连接，可用功能以双方支持的范围为准。",
  unavailable: "原生连接不可用，请在 Android 应用中重试。",
};
export const permissions: Record<string, string> = { view: "查看", tasks: "任务控制", accounts: "账号与设置" };
