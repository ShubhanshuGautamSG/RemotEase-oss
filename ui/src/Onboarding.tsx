import { useState } from 'react'
import { Logo } from './Logo'
import { SetupCheck } from './SetupCheck'
import { Button, Card } from './ui'

/** Where the wizard hands the user: each chosen task lands on its own
 * place — the free Oracle server and "link a provider" are different
 * parts of the Marketplace. */
export type OnboardingDest =
  | 'inventory'
  | 'import'
  | 'free-server'
  | 'link-provider'

/** First-run gate: the wizard only matters while there is nothing to
 * manage yet — one box or one linked provider means the user already
 * found their way in. */
export function needsOnboarding(
  vpsCount: number,
  providerCount: number,
): boolean {
  return vpsCount === 0 && providerCount === 0
}

type Step = 'welcome' | 'choose'

/** Two-step first-run wizard: welcome (with a setup check) → pick a
 * first-box path (or skip). Picking a path finishes the wizard and lands
 * on that task itself — no extra confirmation step. `onDone` fires once. */
export function Onboarding({
  onDone,
}: {
  onDone: (dest: OnboardingDest) => void
}) {
  const [step, setStep] = useState<Step>('welcome')
  const [checking, setChecking] = useState(false)
  const stepNo = step === 'welcome' ? 1 : 2
  const done = onDone

  return (
    <main className="token-gate">
      <div className="onboard">
      <Logo />
      <ol className="steps" aria-label={`Step ${stepNo} of 2`}>
        {[1, 2].map((n) => (
          <li key={n} data-state={n < stepNo ? 'done' : n === stepNo ? 'now' : 'next'} />
        ))}
      </ol>
      {step === 'welcome' && (
        <Card title="Welcome to Remotease">
          <div className="stack">
            <p className="notice">
              Remotease manages your boxes: get a free server in a few
              clicks, import one you already own, or link a cloud provider
              and provision a new one.
            </p>
            {checking ? (
              <SetupCheck />
            ) : (
              <div className="actions">
                <Button size="sm" variant="ghost" title="Check this computer has what Remotease needs" onClick={() => setChecking(true)}>
                  Check this computer
                </Button>
              </div>
            )}
            <div className="actions">
              <Button
                variant="primary"
                autoFocus
                title="Continue to pick how to add your first box"
                onClick={() => setStep('choose')}
              >
                Get started
              </Button>
              <Button variant="ghost" title="Skip straight to Inventory" onClick={() => done('inventory')}>
                Skip
              </Button>
            </div>
          </div>
        </Card>
      )}
      {step === 'choose' && (
        <Card title="Add your first box">
          <div className="stack">
            <div className="actions">
              <Button
                variant="primary"
                autoFocus
                title="Order a free Oracle Cloud server"
                onClick={() => done('free-server')}
              >
                Get a free server
              </Button>
              <Button title="Link a cloud provider account (Hetzner, DigitalOcean, …) with an API token" onClick={() => done('link-provider')}>Link a provider</Button>
              <Button title="Go to the Import page to add a server you already own" onClick={() => done('import')}>Import a VPS</Button>
            </div>
            <p className="notice">
              A free Oracle Cloud server costs nothing; linking a provider
              provisions a paid one; importing brings a server you already
              own. You can do all of them later.
            </p>
            <div className="actions">
              <Button variant="ghost" title="Skip straight to Inventory" onClick={() => done('inventory')}>
                Skip
              </Button>
            </div>
          </div>
        </Card>
      )}
      </div>
    </main>
  )
}
