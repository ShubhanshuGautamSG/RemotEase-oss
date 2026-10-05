import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import { mockFetch, seedToken } from '../test/mocks'
import { Import } from './Import'

describe('Import', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('submits POST /api/cap/vps.import with the form as capability input', async () => {
    const fetchMock = mockFetch({
      'POST /api/cap/vps.import': {
        vps: { id: 3, name: 'vps-1.2.3.4', ip: '1.2.3.4', status: 'reachable' },
        probe: { uname: 'Linux x86_64' },
      },
    })
    const user = userEvent.setup()
    render(<Import />)

    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.type(screen.getByLabelText(/root password/i), 's3cret-pw')
    await user.click(screen.getByRole('button', { name: /import/i }))

    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/cap/vps.import')
    expect(init.method).toBe('POST')
    const body = JSON.parse(init.body as string)
    expect(body).toEqual({
      input: { ip: '1.2.3.4', ssh_port: 22, root_password: 's3cret-pw' },
    })
    expect(init.headers).toMatchObject({ authorization: 'Bearer test-session-token' })
  })

  it('warns that the root password is stored encrypted', () => {
    render(<Import />)
    expect(screen.getByText(/encrypted/i)).toBeInTheDocument()
  })
})
