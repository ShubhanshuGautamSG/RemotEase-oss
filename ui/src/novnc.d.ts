// Minimal type shim for @novnc/novnc (the package ships no .d.ts) —
// only the RFB surface the Local VMs console uses.
declare module '@novnc/novnc' {
  export default class RFB {
    constructor(
      target: HTMLElement,
      url: string,
      options?: {
        shared?: boolean
        credentials?: { username?: string; password?: string; target?: string }
        wsProtocols?: string[]
      },
    )
    disconnect(): void
    sendCtrlAltDel(): void
    addEventListener(
      type: 'connect' | 'disconnect' | 'credentialsrequired' | 'securityfailure' | 'desktopname' | 'bell' | 'clipboard',
      listener: (event: CustomEvent) => void,
    ): void
    removeEventListener(type: string, listener: (event: CustomEvent) => void): void
    scaleViewport: boolean
    clipViewport: boolean
    resizeSession: boolean
    viewOnly: boolean
    focusOnClick: boolean
    readonly capabilities: { power?: boolean }
  }
}
