export function missingCodexWindows(windows: { window: string }[]): string[] {
  return ["5 小时", "周"]
    .filter((label) => !windows.some((item) => item.window === label))
    .map((label) => `${label}窗口：官方未返回该窗口，用量未知。`);
}
