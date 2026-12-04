import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { Shield, RefreshCw, CheckCircle2, AlertCircle, ExternalLink, BookOpen, Activity, Server, BellRing, LogOut, Unlock, UserCheck, Download, Link2, Compass } from 'lucide-react'
import { adminHeaders, signAndSubmit, waitForReceipt, walletAddress, loadWalletKeyPair, toHex, getApiUrl, nblToWei, seedCommitment, DEFAULT_SEED_CHAIN_LEN } from '../lib/chain.js'
import { Page, PageHeader, Card, Field, Button, Notice, Badge, KeyValue, buttonClass, inputClass } from '../components/ui.jsx'

// Public entry point of the network (the Render `nebula-seed` service): libp2p
// over secure WebSocket. Override with VITE_P2P_BOOTSTRAP (comma-separated).
const P2P_BOOTSTRAP = (import.meta.env.VITE_P2P_BOOTSTRAP || '/dns4/nebula-seed.onrender.com/tcp/443/wss')
  .split(',').map((a) => a.trim()).filter(Boolean)
const NODE_IMAGE = import.meta.env.VITE_NODE_IMAGE || 'ghcr.io/fewzfewz/nebula-node:main'
const DOCKER_RUN = `docker run -d --name nebula-node --restart unless-stopped \\
  -p 26656:26656 -p 8545:8545 \\
  -v nebula-data:/data \\
  -v "$PWD/validator_key.json:/data/validator_key.json:ro" \\
  -v "$PWD/validator.toml:/etc/nebula/node.toml:ro" \\
  ${NODE_IMAGE} \\
  start --config /etc/nebula/node.toml --genesis /etc/nebula/multi-genesis.json`

const GRAFANA_URL = import.meta.env.VITE_GRAFANA_URL || (import.meta.env.DEV ? 'http://localhost:3002/d/validator-onboarding/validator-onboarding' : '')
const ONBOARDING_DOC = 'https://github.com/fewzfewz/scratchBlockchain/blob/main/docs/JOIN_NETWORK.md'

const fmtNbl = (wei) => `${(Number(wei || 0) / 1e18).toLocaleString(undefined, { maximumFractionDigits: 4 })} NBL`

/** Sign and submit a staking action from the wallet; resolves to the receipt. */
async function submitStaking(body) {
  const payload = Array.from(new TextEncoder().encode(JSON.stringify(body)))
  const { hash } = await signAndSubmit({ from: walletAddress(), to: null, valueWei: 0, payload })
  return { hash, receipt: await waitForReceipt(hash) }
}

function validatorStatus(v) {
  if (v.tombstoned) return ['Slashed', 'red', 'Removed for double signing. It cannot rejoin.']
  if (v.jailed) return ['Jailed', 'amber', `Out of the set after ${v.missed_in_row} missed proposer turns. Unjail from block ${Number(v.jailed_until).toLocaleString()}.`]
  if (!v.is_active) return ['Leaving', 'neutral', 'All stake is unbonding.']
  return ['Active', 'green', 'In the validator set (changes apply at the next epoch).']
}

const CHECKS = [
  { id: 'health', label: 'Node health', path: '/health' },
  { id: 'status', label: 'Chain status', path: '/status' },
  { id: 'validators', label: 'Validator set', path: '/validators' },
  { id: 'peers', label: 'Peer connectivity', path: '/peers' },
]

export default function ValidatorOnboardPage() {
  const [results, setResults] = useState({})
  const [loading, setLoading] = useState(false)
  const [registerMsg, setRegisterMsg] = useState('')
  const [stakeNbl, setStakeNbl] = useState('1')
  const [commission, setCommission] = useState('10')
  const [registering, setRegistering] = useState(false)
  const [mine, setMine] = useState(null)
  const [staking, setStaking] = useState(null)
  const [unbondNbl, setUnbondNbl] = useState('')
  const [actionMsg, setActionMsg] = useState({ type: 'info', text: '' })
  const [acting, setActing] = useState('')
  const [peerMultiaddr, setPeerMultiaddr] = useState('')
  const [peerMsg, setPeerMsg] = useState({ type: 'info', text: '' })
  const [connectingPeer, setConnectingPeer] = useState(false)

  const loadMine = async () => {
    const me = walletAddress()
    if (!me) return
    try {
      const [vals, st] = await Promise.all([
        window.fetch(`${getApiUrl()}/validators`).then((r) => r.json()),
        window.fetch(`${getApiUrl()}/staking`).then((r) => r.json()),
      ])
      const list = Array.isArray(vals) ? vals : vals.validators || []
      setMine(list.find((v) => v.address?.toLowerCase() === me.toLowerCase()) || null)
      setStaking(st)
    } catch { /* the pre-flight checks report connectivity */ }
  }

  useEffect(() => {
    loadMine()
    const t = setInterval(loadMine, 5000)
    return () => clearInterval(t)
  }, [])

  const runAction = async (name, body, done) => {
    setActing(name)
    setActionMsg({ type: 'info', text: 'Submitting…' })
    try {
      const { hash, receipt } = await submitStaking(body)
      setActionMsg(receipt?.success
        ? { type: 'ok', text: `${done} (tx ${hash.slice(0, 10)}…)` }
        : { type: 'err', text: `Failed: ${receipt?.revert_reason || 'not included yet'}` })
      loadMine()
    } catch (e) {
      setActionMsg({ type: 'err', text: e.message })
    } finally {
      setActing('')
    }
  }

  const runChecks = async () => {
    setLoading(true)
    const next = {}
    for (const check of CHECKS) {
      try {
        const r = await window.fetch(`${getApiUrl()}${check.path}`)
        next[check.id] = { ok: r.ok, detail: r.ok ? 'OK' : `HTTP ${r.status}` }
      } catch (e) {
        next[check.id] = { ok: false, detail: e.message }
      }
    }
    setResults(next)
    setLoading(false)
  }

  useEffect(() => {
    runChecks()
  }, [])

  const registerValidator = async () => {
    const myAddr = walletAddress()
    if (!myAddr) {
      setRegisterMsg('Create a wallet first — a validator registers itself with a signed transaction.')
      return
    }
    const stake = parseFloat(stakeNbl)
    const rate = parseInt(commission, 10)
    if (!(stake >= 1)) { setRegisterMsg('Stake at least 1 NBL'); return }
    if (!(rate >= 0 && rate <= 100)) { setRegisterMsg('Commission is a percentage from 0 to 100'); return }
    setRegistering(true)
    try {
      // A signed staking transaction: bonds the stake from this wallet and
      // registers it as a validator once the transaction is in a block.
      const payload = Array.from(
        new TextEncoder().encode(
          JSON.stringify({
            action: 'register_validator',
            stake: nblToWei(stakeNbl).toString(),
            commission_rate: rate,
            // Commits to this key's proposer-seed chain (hashed here, a few seconds).
            seed_commitment: seedCommitment(loadWalletKeyPair().seed),
            seed_chain_length: DEFAULT_SEED_CHAIN_LEN,
          }),
        ),
      )
      const { hash } = await signAndSubmit({ from: myAddr, to: null, valueWei: 0, payload })
      setRegisterMsg(`Registration submitted (tx ${hash.slice(0, 12)}…) — waiting for inclusion`)
      const receipt = await waitForReceipt(hash)
      setRegisterMsg(
        receipt?.success
          ? `Registered: you join the validator set at the next epoch${staking?.next_epoch_at ? ` (block ${Number(staking.next_epoch_at).toLocaleString()})` : ''}`
          : `Registration failed: ${receipt?.revert_reason || 'not included yet'}`,
      )
      if (receipt?.success) { runChecks(); loadMine() }
    } catch (e) {
      setRegisterMsg('Error: ' + e.message)
    } finally {
      setRegistering(false)
    }
  }


  const steps = [
    { n: 1, title: 'Provision a machine', body: 'Any always-on Linux host with Docker: 2+ cores, 4 GB RAM, 20 GB SSD for the testnet. No inbound ports are required (the node dials the public seed over WebSocket); opening P2P 26656 lets other nodes dial you too.' },
    { n: 2, title: 'Get the node', body: `Pull ${NODE_IMAGE} (or build: cargo build -p node --release). The image contains the network genesis at /etc/nebula/multi-genesis.json.` },
    { n: 3, title: 'Key', body: 'Download validator_key.json below: it is your wallet key, which becomes your consensus key when you register. Keep it secret and back it up.' },
    { n: 4, title: 'Config', body: 'Download validator.toml below: numeric chain ID 1, the public seed as bootstrap peer, data in /data.' },
    { n: 5, title: 'Start & sync', body: 'Run the Docker command below. The node syncs from genesis (logs: "Processed block"); wait until it reaches the explorer height before registering.' },
    { n: 6, title: 'Register stake', body: 'Submit a signed register_validator transaction (bonds min 1 NBL), or a delegate transaction, via POST /submit_tx.' },
    { n: 7, title: 'Monitor & alert', body: 'Scrape :9090/metrics in Prometheus/Grafana; Alertmanager fires on ValidatorDown / ConsensusStalled.' },
  ]

  const connectPeer = async (e) => {
    e.preventDefault()
    const multiaddr = peerMultiaddr.trim()
    if (!multiaddr) return
    setConnectingPeer(true)
    setPeerMsg({ type: 'info', text: 'Dialing peer…' })
    try {
      const r = await window.fetch(`${getApiUrl()}/connect_peer`, {
        method: 'POST',
        headers: adminHeaders(),
        body: JSON.stringify({ multiaddr }),
      })
      const d = await r.json()
      if (d.status !== 'success') throw new Error(d.error || 'Failed to connect peer')
      setPeerMsg({ type: 'ok', text: `Dialing ${multiaddr}` })
      setPeerMultiaddr('')
      runChecks()
    } catch (err) {
      setPeerMsg({ type: 'err', text: err.message })
    } finally {
      setConnectingPeer(false)
    }
  }

  const downloadValidatorKey = () => {
    const kp = loadWalletKeyPair()
    if (!kp) return
    const payload = {
      secret_key: toHex(kp.seed),
      public_key: toHex(kp.publicKey),
      key_type: 'ml-dsa-65',
    }
    const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = 'validator_key.json'
    a.click()
    URL.revokeObjectURL(url)
  }

  const downloadValidatorToml = () => {
    const toml = `[network]
chain_id = "modular-testnet-1"
# Must match the network: signed into every transaction and vote.
numeric_chain_id = 1
p2p_port = 26656
rpc_port = 26657
# The public seed node (libp2p over secure WebSocket).
bootstrap_nodes = [${P2P_BOOTSTRAP.map((a) => `"${a}"`).join(', ')}]

[consensus]
block_time_ms = 3000
max_validators = 100

[validator]
enabled = true
commission_rate = "${commission || '10'}"

[storage]
data_dir = "/data"

[api]
enabled = true
address = "0.0.0.0:8545"
cors_origins = ["*"]
dev_mode = false

[metrics]
enabled = true
address = "0.0.0.0:9090"
`
    const blob = new Blob([toml], { type: 'text/plain' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = 'validator.toml'
    a.click()
    URL.revokeObjectURL(url)
  }

  const myAddr = walletAddress()
  const regKind = /^Registered/.test(registerMsg) || /submitted/.test(registerMsg) ? 'ok' : /fail|Error|first|least|percentage/.test(registerMsg) ? 'err' : 'info'

  return (
    <Page width="max-w-5xl">
      <PageHeader icon={Shield} eyebrow="Validators" title="Run a validator"
        description="Check your node, register with a signed staking transaction, and watch it in the validator set."
        actions={<>
          <a href={ONBOARDING_DOC} target="_blank" rel="noopener noreferrer" className={buttonClass('secondary', 'sm')}><BookOpen className="w-4 h-4" /> Guide</a>
          {GRAFANA_URL && (
            <a href={GRAFANA_URL} target="_blank" rel="noopener noreferrer" className={buttonClass('secondary', 'sm')}><ExternalLink className="w-4 h-4" /> Grafana</a>
          )}
        </>} />

      <Card
        title="How to test & become a validator (Quick Guide)"
        icon={BookOpen}
        className="mb-6"
        description="New to Nebula? Follow these 3 steps to get test NBL, launch your node, and start earning rewards."
      >
        <div className="grid md:grid-cols-3 gap-4 mb-4">
          <div className="p-4 rounded-xl bg-slate-50 dark:bg-slate-950/50 border border-slate-200/80 dark:border-slate-800">
            <div className="text-xs font-semibold uppercase tracking-wider text-cyan-600 dark:text-cyan-400 mb-1">1. Get Wallet &amp; NBL</div>
            <p className="text-xs text-slate-600 dark:text-slate-300 leading-relaxed">
              Create a Nebula wallet on <Link to="/wallet" className="underline font-medium">/wallet</Link> (or connect MetaMask to switch to NBL / bridge ETH on <Link to="/bridge" className="underline font-medium">/bridge</Link>), then claim free test NBL on <Link to="/faucet" className="underline font-medium">/faucet</Link> (min <strong>1 NBL</strong> stake).
            </p>
          </div>
          <div className="p-4 rounded-xl bg-slate-50 dark:bg-slate-950/50 border border-slate-200/80 dark:border-slate-800">
            <div className="text-xs font-semibold uppercase tracking-wider text-cyan-600 dark:text-cyan-400 mb-1">2. Start Your Node</div>
            <p className="text-xs text-slate-600 dark:text-slate-300 leading-relaxed">
              Download <code className="font-mono">validator_key.json</code> and <code className="font-mono">validator.toml</code> below, run the Docker command, and register once it has synced to the current height.
            </p>
          </div>
          <div className="p-4 rounded-xl bg-slate-50 dark:bg-slate-950/50 border border-slate-200/80 dark:border-slate-800">
            <div className="text-xs font-semibold uppercase tracking-wider text-cyan-600 dark:text-cyan-400 mb-1">3. Register &amp; Earn</div>
            <p className="text-xs text-slate-600 dark:text-slate-300 leading-relaxed">
              Submit <strong>Register my wallet as validator</strong> below. You join at the next epoch and earn block rewards + gas fees + delegator commission.
            </p>
          </div>
        </div>
        <div className="flex flex-wrap gap-2">
          <Link to="/wallet" className={buttonClass('secondary', 'sm')}>Open Wallet / MetaMask</Link>
          <Link to="/faucet" className={buttonClass('secondary', 'sm')}>Claim Free NBL</Link>
          <Link to="/bridge" className={buttonClass('secondary', 'sm')}>Bridge ETH → NBL</Link>
        </div>
      </Card>

      <div className="grid lg:grid-cols-2 gap-6 mb-6 items-start">
        <Card title="Pre-flight checks" icon={Activity} description={getApiUrl()}
          actions={<Button variant="ghost" size="sm" icon={RefreshCw} loading={loading} onClick={runChecks}>Run checks</Button>}>
          <ul className="divide-y divide-slate-100 dark:divide-slate-800 -my-2">
            {CHECKS.map(({ id, label }) => {
              const r = results[id]
              return (
                <li key={id} className="flex items-center justify-between gap-3 py-2.5 text-sm">
                  <span className="text-slate-700 dark:text-slate-200">{label}</span>
                  {r ? (
                    <span className={`inline-flex items-center gap-1.5 text-xs ${r.ok ? 'text-emerald-600 dark:text-emerald-400' : 'text-rose-600 dark:text-rose-400'}`}>
                      {r.ok ? <CheckCircle2 className="w-4 h-4" /> : <AlertCircle className="w-4 h-4" />}{r.detail}
                    </span>
                  ) : <span className="text-xs text-slate-400">…</span>}
                </li>
              )
            })}
          </ul>
          <form onSubmit={connectPeer} className="mt-4 pt-4 border-t border-slate-100 dark:border-slate-800 space-y-2">
            <Field label="Connect P2P peer">
              <div className="flex gap-2">
                <input value={peerMultiaddr} onChange={(e) => setPeerMultiaddr(e.target.value)} placeholder="/dns4/nebula-validator-1/tcp/26656" className={`${inputClass} font-mono text-xs`} />
                <Button type="submit" variant="secondary" icon={Link2} loading={connectingPeer}>Dial</Button>
              </div>
            </Field>
            <Notice type={peerMsg.type}>{peerMsg.text}</Notice>
          </form>
        </Card>

        <Card title="Register" icon={Shield} description="Bonds your stake from this wallet. Proposer turns are proportional to stake.">
          <div className="space-y-4">
            <Field label="Validator address" hint={myAddr ? 'Your wallet — validators register themselves.' : undefined}>
              <input readOnly value={myAddr || ''} placeholder="Create a wallet first" className={`${inputClass} font-mono text-xs`} />
            </Field>
            <div className="grid grid-cols-2 gap-3">
              <Field label="Stake (NBL)"><input value={stakeNbl} onChange={(e) => setStakeNbl(e.target.value)} inputMode="decimal" className={inputClass} /></Field>
              <Field label="Commission (%)"><input value={commission} onChange={(e) => setCommission(e.target.value)} inputMode="numeric" className={inputClass} /></Field>
            </div>
            <Notice type="warn">Only register if you will run a node with this key: until it joins, your proposer turns time out and slow the chain.</Notice>
            <Button icon={Shield} loading={registering} onClick={registerValidator} className="w-full">Register my wallet as validator</Button>
            {myAddr && (
              <div className="pt-2 border-t border-slate-100 dark:border-slate-800 space-y-2">
                <div className="text-xs text-slate-500">Export your wallet key &amp; config to run a real node behind this validator:</div>
                <div className="grid grid-cols-2 gap-2">
                  <Button type="button" variant="secondary" size="sm" icon={Download} onClick={downloadValidatorKey}>validator_key.json</Button>
                  <Button type="button" variant="secondary" size="sm" icon={Download} onClick={downloadValidatorToml}>validator.toml</Button>
                </div>
                <pre className="text-[11px] font-mono bg-slate-50 dark:bg-slate-950/50 border border-slate-100 dark:border-slate-800 rounded-xl p-2.5 overflow-x-auto whitespace-pre">{DOCKER_RUN}</pre>
                <div className="text-[11px] text-slate-500">Full node only (no voting)? Set <code className="font-mono">enabled = false</code> under <code className="font-mono">[validator]</code> and skip registering. Guide: docs/JOIN_NETWORK.md.</div>
              </div>
            )}
            <Notice type={regKind}>{registerMsg}</Notice>
          </div>
        </Card>
      </div>

      {mine && (() => {
        const [label, tone, detail] = validatorStatus(mine)
        const height = staking?.height || 0
        const canUnjail = mine.jailed && !mine.tombstoned && height >= mine.jailed_until
        const myUnbonding = (staking?.unbonding || []).filter((u) => u.owner?.toLowerCase() === mine.address.toLowerCase())
        const p = staking?.params
        return (
          <Card title="Your validator" icon={UserCheck} className="mb-6"
            actions={<Badge tone={tone}>{label}</Badge>}
            description={detail}>
            <div className="grid lg:grid-cols-2 gap-6">
              <KeyValue rows={[
                ['Own stake', fmtNbl(mine.stake)],
                ['Delegated to you', fmtNbl(mine.total_delegated)],
                ['Blocks proposed', Number(mine.blocks_produced || 0).toLocaleString()],
                ['Missed turns in a row', `${mine.missed_in_row || 0}${p ? ` / ${p.max_missed_turns} before jail` : ''}`],
                ...(mine.slashed && mine.slashed !== '0' ? [['Slashed', fmtNbl(mine.slashed)]] : []),
                ...myUnbonding.map((u, i) => [`Unbonding #${i + 1}`, `${fmtNbl(u.amount)} at block ${Number(u.release_at).toLocaleString()}`]),
              ]} />
              <div className="space-y-4">
                <Field label="Unbond (NBL)" hint={p ? `Returned to your balance ${p.unbonding_blocks} blocks later. Keep at least 1 NBL, or unbond everything to leave.` : undefined}>
                  <div className="flex gap-2">
                    <input value={unbondNbl} onChange={(e) => setUnbondNbl(e.target.value)} inputMode="decimal" placeholder="0.0" className={inputClass} />
                    <Button variant="secondary" icon={LogOut} loading={acting === 'unbond'} disabled={!(parseFloat(unbondNbl) > 0)}
                      onClick={() => runAction('unbond', { action: 'unbond', amount: nblToWei(unbondNbl).toString() }, 'Unbonding started')}>
                      Unbond
                    </Button>
                  </div>
                </Field>
                {mine.jailed && !mine.tombstoned && (
                  <Button icon={Unlock} loading={acting === 'unjail'} disabled={!canUnjail} className="w-full"
                    onClick={() => runAction('unjail', { action: 'unjail' }, 'Unjailed: you rejoin at the next epoch')}>
                    {canUnjail ? 'Unjail' : `Unjail at block ${Number(mine.jailed_until).toLocaleString()}`}
                  </Button>
                )}
                <Notice type={actionMsg.type}>{actionMsg.text}</Notice>
              </div>
            </div>
          </Card>
        )
      })()}

      <Card title="Operator checklist" icon={Server}>
        <ol className="grid md:grid-cols-2 gap-x-8 gap-y-5">
          {steps.map(({ n, title, body }) => (
            <li key={n} className="flex gap-3">
              <span className="w-7 h-7 shrink-0 rounded-full bg-blue-500/10 text-blue-700 dark:text-blue-300 text-xs font-semibold flex items-center justify-center">{n}</span>
              <div>
                <p className="text-sm font-medium text-slate-900 dark:text-white">{title}</p>
                <p className="mt-0.5 text-sm text-slate-500">{body}</p>
              </div>
            </li>
          ))}
        </ol>
        <div className="mt-6 pt-4 border-t border-slate-100 dark:border-slate-800 flex flex-wrap items-center justify-between gap-3 text-xs text-slate-500">
          <span className="inline-flex items-center gap-1.5"><BellRing className="w-3.5 h-3.5" /> Alerts: ValidatorDown, ConsensusStalled, LowPeerCount → Alertmanager</span>
          <Link to="/explorer?tab=validators" className="inline-flex items-center gap-1.5 font-medium text-blue-600 dark:text-blue-300 hover:underline"><Compass className="w-3.5 h-3.5" /> Validator set</Link>
        </div>
      </Card>
    </Page>
  )
}
