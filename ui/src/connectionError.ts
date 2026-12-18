/** Plain-words versions of the errors an SSH connection attempt produces.
 * Keep the cause wording in step with `plain_connection_error` in
 * `crates/remotease-core/src/cli/out.rs`, which does the same for the CLI. */
export interface ConnectionProblem {
  /** What happened, with the internals stripped. */
  summary: string
  /** The most likely reason and what to check, or null when unknown. */
  cause: string | null
}

const RULES: { test: RegExp; cause: string }[] = [
  {
    test: /connection refused|os error 111/i,
    cause:
      'Nothing is listening on that address and port — SSH is not running there, the port is wrong, or a firewall is refusing it.',
  },
  {
    test: /timed out|timeout|os error 110/i,
    cause:
      'The box did not answer — the IP is probably wrong, the box is off, or a firewall is silently dropping the traffic.',
  },
  {
    test: /no route to host|network is unreachable|os error 113|os error 101/i,
    cause: 'There is no network path to that address — check the IP and your own connection.',
  },
  {
    test: /failed to lookup|name or service not known|dns/i,
    cause: 'That host name could not be resolved — check the spelling, or use the IP address.',
  },
  {
    test: /key is encrypted|passphrase/i,
    cause: 'That key is passphrase-protected — enter its passphrase.',
  },
  {
    test: /authentication failed|permission denied|auth.*(rejected|failed)|publickey/i,
    cause:
      'The box rejected the login — the user, password or key is wrong. Cloud images usually log in as ubuntu, opc or ec2-user rather than root.',
  },
  {
    test: /host key|fingerprint/i,
    cause:
      'The box presented a different host key than the one saved — it may have been rebuilt, or something is intercepting the connection.',
  },
]

/** Strip the repeated "internal error:" / "vps N unreachable:" scaffolding. */
export function stripInternals(raw: string): string {
  return raw
    .replace(/(internal error|internal|invalid input):\s*/gi, '')
    .replace(/vps \d+ (recorded but )?unreachable:\s*/i, '')
    .replace(/\s+/g, ' ')
    .trim()
}

export function explainConnectionError(raw: string): ConnectionProblem {
  const summary = stripInternals(raw)
  const rule = RULES.find((r) => r.test.test(summary))
  return { summary, cause: rule?.cause ?? null }
}
