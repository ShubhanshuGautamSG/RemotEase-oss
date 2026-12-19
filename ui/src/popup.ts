/** Open a window for a URL that is only known after an async call.
 *
 * Browsers block `window.open` once the click's user activation is gone, which
 * an `await` can cause. So the (blank) window is opened first, synchronously
 * inside the click, and pointed at the URL when it arrives. If even that is
 * blocked, the caller gets the URL back to show as a plain link. */
export async function openWindowFor(getUrl: () => Promise<string>): Promise<{ url: string; blocked: boolean }> {
  const win = window.open('', '_blank')
  if (win) win.opener = null
  try {
    const url = await getUrl()
    if (win) {
      win.location.href = url
      return { url, blocked: false }
    }
    return { url, blocked: true }
  } catch (e) {
    win?.close()
    throw e
  }
}
