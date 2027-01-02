import type { DesktopManager, StopPrompt } from './types'

type Invoke = <T>(command: string, arguments_?: Record<string, unknown>) => Promise<T>

/** 共用界面通过固定的管理操作访问宿主，调用方无法传入任意命令或系统路径。 */
export function desktopApi(): DesktopManager | undefined {
  if (window.desktopManager) return window.desktopManager
  const tauri = window as Window & { __TAURI__?: { core: {
    invoke: Invoke
    Channel: new <T>() => { onmessage: (message: T) => void }
  } } }
  const invoke = tauri.__TAURI__?.core.invoke
  if (!invoke) return undefined

  async function request<T>(command: string, input?: unknown): Promise<T> {
    try {
      return await invoke<T>(command, input === undefined ? undefined : { input })
    } catch (error) {
      throw new Error(typeof error === 'string' && !error.startsWith('Command ')
        ? error : '管理服务暂不可用，请稍后重试')
    }
  }

  return {
    observeStop: receive => {
      const channel = new tauri.__TAURI__!.core.Channel<StopPrompt | null>()
      channel.onmessage = receive
      return invoke('manager_observe_stop', { channel })
    },
    answerStop: (id, confirmed) => invoke('manager_answer_stop', { id, confirmed }),
    getContext: () => request('manager_context'),
    chooseWorker: () => request('manager_choose_worker'),
    status: () => request('manager_status'),
    readConfig: () => request('manager_read_config'),
    saveConfig: input => request('manager_save_config', input),
    readLogs: input => request('manager_read_logs', input),
    setBackgroundSync: input => request('manager_set_background_sync', input),
    setStartup: input => request('manager_set_startup', input),
    restart: () => request('manager_restart'),
    start: () => request('manager_start'),
    stop: () => request('manager_stop'),
  }
}
