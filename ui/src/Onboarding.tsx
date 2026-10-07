import { useState } from 'react'
import { Logo } from './Logo'
import { Button, Card } from './ui'

/** Pages the wizard can hand the user to once it finishes. */
export type OnboardingDest = 'inventory' | 'import' | 'marketplace'

/** First-run gate: the wizard only matters while there is nothing to
 * manage yet — one box or one linked provider means the user already
 * found their way in. */
export function needsOnboarding(
  vpsCount: number,
  providerCount: number,
): boolean {
  return vpsCount === 0 && providerCount === 0
}

type Step = 'welcome' | 'choose' | 'done'

const DONE_CTA: Record<OnboardingDest, string> = {
  inventory: 'Go to Inventory',
  marketplace: 'Open Marketplace',
  import: 'Open Import',
}

const DONE_HINT: Record<OnboardingDest, string> = {
  inventory:
    'You can add a box anytime from Import or the Marketplace.',
  marketplace: 'Link a provider account to provision your first box.',
  import: 'Import a server you already own — name, IP and SSH user.',
}

/** Three-step first-run wizard: welcome → pick a first-box path (or
 * skip) → done lands on the picked page. Every step is skippable and
 * finishing always calls `onDone` exactly once. */
export function Onboarding({
  onDone,
}: {
  onDone: (dest: OnboardingDest) => void
}) {
  const [step, setStep] = useState<Step>('welcome')
  const [dest, setDest] = useState<OnboardingDest>('inventory')

  const done = (d: OnboardingDest) => {
    setDest(d)
    setStep('done')
  }

  const stepNo = step === 'welcome' ? 1 : step === 'choose' ? 2 : 3
  return (
    <main className="token-gate">
      <div className="onboard">
      <Logo />
      <ol className="steps" aria-label={`Step ${stepNo} of 3`}>
        {[1, 2, 3].map((n) => (
          <li key={n} data-state={n < stepNo ? 'done' : n === stepNo ? 'now' : 'next'} />
        ))}
      </ol>
      {step === 'welcome' && (
        <Card title="Welcome to Remotease">
          <div className="stack">
            <p className="notice">
              Remotease manages your boxes: import a server you already
              own, or link a cloud provider and provision a new one.
            </p>
            <div className="actions">
              <Button
                variant="primary"
                autoFocus
                onClick={() => setStep('choose')}
              >
                Get started
              </Button>
              <Button variant="ghost" onClick={() => done('inventory')}>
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
                onClick={() => done('marketplace')}
              >
                Link a provider
              </Button>
              <Button onClick={() => done('import')}>Import a VPS</Button>
            </div>
            <p className="notice">
              Link a provider to provision a new box, or import a server
              you already own — you can do both later.
            </p>
            <div className="actions">
              <Button variant="ghost" onClick={() => done('inventory')}>
                Skip
              </Button>
            </div>
          </div>
        </Card>
      )}
      {step === 'done' && (
        <Card title="You're all set">
          <div className="stack">
            <p className="notice">{DONE_HINT[dest]}</p>
            <div className="actions">
              <Button variant="primary" autoFocus onClick={() => onDone(dest)}>
                {DONE_CTA[dest]}
              </Button>
            </div>
          </div>
        </Card>
      )}
      </div>
    </main>
  )
}
