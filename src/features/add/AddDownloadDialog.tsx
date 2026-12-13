import { useQuery } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, FileUp, FolderOpen, Globe, KeyRound, TriangleAlert } from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import { toast } from 'sonner';
import { availability, cleartextWarning } from '../../capabilities';
import { Button } from '../../components/Button';
import { Tooltip } from '../../components/Tooltip';
import { Checkbox } from '../../components/Checkbox';
import { OrderFields } from '../torrents/OrderFields';
import { RememberTrackers } from '../torrents/RememberTrackers';
import { Dialog } from '../../components/Dialog';
import { Field } from '../../components/Field';
import { Input } from '../../components/Input';
import { Select } from '../../components/Select';
import { Textarea } from '../../components/Textarea';
import type { AddRequest, AddResult, SeedPolicy, Settings, StoppedDownload } from '../../contract';
import { api } from '../../lib/api';
import { toApiError } from '../../lib/errors';
import { formatBytes } from '../../lib/format';
import { useCapabilities, useCategories, useSettings } from '../../lib/queries';
import { nameForDownload } from '../../naming';
import { useUiStore, type AddPrefill } from '../../stores/ui';
import { MirrorPicker } from '../mirrors/MirrorPicker';
import { useTipStore } from '../tips/tips';
import { showDownload } from '../downloads/showDownload';
import { FileTree } from '../torrents/FileTree';
import { SeedingFields } from '../torrents/SeedingFields';
import { fileChoice, selectedSize, VERSION_LABEL } from '../torrents/torrentLogic';
import { AddOutcomeFooter, AddOutcomeView } from './AddOutcomeView';
import { plural, sortOutcome, type Outcome } from './outcome';
import { expandLinks, linkForDisplay, linkKind, linkProblem, MAX_ADD, parseChecksum, parseHeaders, splitLinks } from './addLogic';
import { StartAtFields } from '../../components/StartAtFields';
import { nextFullHour } from '../../lib/format';

/** The category list's "Automatic" entry; never a category id, which is a UUID. Sent to the native side as null. */
const AUTOMATIC = '__automatic';
const categoryOrNull = (id: string) => (id === AUTOMATIC ? null : id);

const baseName = (path: string) => path.split(/[\\/]/).pop() ?? path;

function useDebounced<T>(value: T, ms: number): T {
  const [debounced, setDebounced] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => { setDebounced(value); }, ms);
    return () => { clearTimeout(t); };
  }, [value, ms]);
  return debounced;
}

/** The Add download dialog (#60, V1 #42): one form for links, magnet links and `.torrent` files. */
/** How the Links field opens its error for `bad` lines: left out when other links are added (#562). */
function leftOut(bad: number, others: boolean): string {
  if (others) return bad === 1 ? '1 line can’t be added and is left out. ' : `${String(bad)} lines can’t be added and are left out. `;
  return bad === 1 ? '' : `${String(bad)} lines can’t be added. `;
}

export function AddDownloadDialog() {
  const { open, prefill } = useUiStore((s) => s.addDialog);
  const closeAdd = useUiStore((s) => s.closeAdd);
  // New torrents start with the saved defaults (#30); V1's when they can't be read.
  const settings = useSettings();
  if (!open || settings.isPending) return null;
  // A new prefill, from a drop or the browser, starts a fresh form.
  return <AddForm key={JSON.stringify(prefill)} prefill={prefill} defaults={settings.data?.newTorrents ?? null} onClose={closeAdd} />;
}

/** Whether the request carries a login, custom headers or an SSH key: what remembering saves (#70). */
const hasLogin = (r: AddRequest) => r.credentials !== null || r.sshKey !== null || r.headers.length > 0;

function AddForm({ prefill, defaults, onClose }: { prefill: AddPrefill | null; defaults: Settings['newTorrents'] | null; onClose: () => void }) {
  const { data: categories } = useCategories();
  const { data: capabilities } = useCapabilities();

  const [text, setText] = useState(prefill?.links ?? '');
  const [torrentFiles, setTorrentFiles] = useState<string[]>(prefill?.torrentFiles ?? []);
  // Metalink files on this computer (#222): each adds every file it lists.
  const [metalinkFiles, setMetalinkFiles] = useState<string[]>([]);
  const [fileName, setFileName] = useState(prefill?.fileName ?? '');
  const [directory, setDirectory] = useState('');
  const [categoryId, setCategoryId] = useState(AUTOMATIC);
  const [createDirectory, setCreateDirectory] = useState(false);
  const [startAtOn, setStartAtOn] = useState(false);
  /** Mirrors chosen for one direct link (#324). */
  const [mirrors, setMirrors] = useState<string[]>([]);
  const [startAt, setStartAt] = useState(() => nextFullHour());
  const [requireEncryption, setRequireEncryption] = useState(false);
  const [chooseFiles, setChooseFiles] = useState(defaults?.chooseFilesForMagnets ?? false);
  // In order (#470, PO decision: two separate switches), off by default.
  const [inOrder, setInOrder] = useState(false);
  const [endsFirst, setEndsFirst] = useState(false);
  // A torrent's seeding, upload limit and, for a single `.torrent` file, its files (#63).
  const [seeding, setSeeding] = useState<SeedPolicy>(defaults?.seeding ?? { mode: 'never' });
  const [uploadLimit, setUploadLimit] = useState(defaults && defaults.uploadLimitKib > 0 ? String(defaults.uploadLimitKib) : '');
  const [chosenFiles, setChosenFiles] = useState<Set<number> | null>(null);
  const [advanced, setAdvanced] = useState(false);
  const [connections, setConnections] = useState('');
  const [speedLimit, setSpeedLimit] = useState('');
  const [referrer, setReferrer] = useState(prefill?.referrer ?? '');
  const [headersText, setHeadersText] = useState('');
  const [userName, setUserName] = useState('');
  const [password, setPassword] = useState('');
  const [keyPath, setKeyPath] = useState('');
  const [passphrase, setPassphrase] = useState('');
  // Saving the login in the system keychain needs the user's consent each time (PO decision on #70).
  const [remember, setRemember] = useState(false);
  // A torrent's trackers in the keychain (#472, ADR-0021), off by default.
  const [rememberTrackers, setRememberTrackers] = useState(false);
  const [checksumText, setChecksumText] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  /** The link being sent to a stopped download (#540), while it is. */
  const [continuing, setContinuing] = useState<string | null>(null);

  const files = torrentFiles.length + metalinkFiles.length;
  // One link per line; a line that isn't a link is left out, and the others are added (#562).
  const lines = useMemo(() => (files > 0 ? [] : splitLinks(text)), [text, files]);
  const invalid = lines.filter((l) => linkProblem(l, capabilities) !== null);
  const firstInvalid = invalid[0];
  // Pattern links such as file[001-100].zip become one link per value (#468).
  const expanded = useMemo(() => expandLinks(lines.filter((l) => linkProblem(l, capabilities) === null)), [lines, capabilities]);
  const links = expanded.links;
  const pattern = expanded.patterns[0];
  const kinds = links.map(linkKind);
  const single = links.length === 1 && files === 0 ? links[0] : undefined;
  const singleDirect = single !== undefined && (kinds[0] === 'http' || kinds[0] === 'ftp' || kinds[0] === 'sftp') ? single : undefined;
  /** The one `http`, `https` or `ftp` link mirrors can be chosen for (#324). */
  const mirrorLink = single !== undefined && (kinds[0] === 'http' || kinds[0] === 'ftp') ? single : undefined;
  const torrentMode = torrentFiles.length > 0 || kinds.some((k) => k === 'magnet' || k === 'torrentLink');
  const hasSftp = kinds.includes('sftp');
  const plainFtp = links.find((l) => cleartextWarning(l, false) !== null);
  const knownExtensions = useMemo(() => new Set((categories ?? []).flatMap((c) => c.extensions)), [categories]);
  const linkName = singleDirect === undefined ? null : nameForDownload(singleDirect, null, knownExtensions);
  const typedName = singleDirect === undefined || fileName.trim() === '' ? null : nameForDownload(singleDirect, fileName, knownExtensions);
  const headers = parseHeaders(headersText);
  const checksum = parseChecksum(checksumText);
  const tooMany = links.length + files > MAX_ADD;
  // Until the engine has said what it can do, Metalink files aren't offered.
  const metalink = capabilities ? availability(capabilities, 'metalink') : { available: false, reason: null };

  // What adding would do: the folder, the category, and whether the name is taken (#31).
  // Debounced as one string, so an unchanged question is the same value between renders.
  const asked = useDebounced(JSON.stringify([singleDirect ?? '', directory.trim(), fileName.trim(), categoryId]), 300);
  const check = useQuery({
    queryKey: ['destination', asked] as const,
    queryFn: () => {
      const [url, dir, name, category] = JSON.parse(asked) as [string, string, string, string];
      return api.checkDestination(url, dir || null, url === '' ? null : name || null, categoryOrNull(category));
    },
    retry: false,
  });
  const dest = check.data;
  // A missing folder the user chose needs their consent; an automatic one is the settings' or the category's.
  const missingChosen = directory.trim() !== '' && dest !== undefined && !dest.directoryExists && !dest.automaticDirectory;
  const autoCategory = categoryId === AUTOMATIC && dest?.categoryId ? categories?.find((c) => c.id === dest.categoryId) : undefined;

  // One `.torrent` file is previewed, so its files can be chosen (V1's `inspect_torrent_file`).
  const previewed = torrentFiles.length === 1 ? torrentFiles[0] : undefined;
  const preview = useQuery({
    queryKey: ['torrent-preview', previewed ?? ''] as const,
    queryFn: () => api.previewTorrent(previewed ?? ''),
    enabled: previewed !== undefined,
    retry: false,
  });
  const torrentFilesOf = preview.data?.contents.files ?? [];
  const chosen = chosenFiles ?? new Set(torrentFilesOf.map((f) => f.index));
  const choice = fileChoice(torrentFilesOf, chosen);

  const nothing = links.length === 0 && files === 0;
  const blocked = nothing || expanded.error !== null || tooMany || headers.error !== null || checksum.error !== null || (missingChosen && !createDirectory);

  const browse = async () => {
    try {
      const picked = await api.chooseDirectory(directory.trim() || dest?.directory || null);
      if (picked) setDirectory(picked);
    } catch (e) {
      toast.error(toApiError(e).message);
    }
  };
  const pickTorrents = async () => {
    try {
      const picked = await api.chooseTorrents();
      if (picked.length > 0) setTorrentFiles(picked);
    } catch (e) {
      toast.error(toApiError(e).message);
    }
  };
  const pickMetalinks = async () => {
    try {
      const picked = await api.chooseMetalinks();
      if (picked.length > 0) setMetalinkFiles(picked);
    } catch (e) {
      toast.error(toApiError(e).message);
    }
  };
  const pickKey = async () => {
    try {
      const picked = await api.chooseSshKey();
      if (picked) setKeyPath(picked);
    } catch (e) {
      toast.error(toApiError(e).message);
    }
  };

  const request = (over: Partial<AddRequest>): AddRequest => ({
    links,
    torrentFiles,
    metalinkFiles,
    directory: directory.trim() || null,
    fileName: singleDirect !== undefined && fileName.trim() !== '' ? fileName.trim() : null,
    categoryId: categoryOrNull(categoryId),
    createDirectory: missingChosen && createDirectory,
    onConflict: 'ask',
    allowDuplicate: false,
    startPaused: false,
    connections: Number(connections) > 0 ? Math.floor(Number(connections)) : null,
    speedLimitKib: Number(speedLimit) > 0 ? Math.floor(Number(speedLimit)) : 0,
    headers: headers.headers,
    referrer: referrer.trim() || null,
    credentials: userName.trim() ? { userName: userName.trim(), password } : null,
    sshKey: hasSftp && keyPath.trim() ? { path: keyPath.trim(), passphrase: passphrase || null } : null,
    checksum: checksum.checksum,
    requireEncryption: plainFtp !== undefined && requireEncryption,
    chooseFiles: torrentMode && chooseFiles,
    fileChoices: previewed !== undefined && preview.data && choice.files !== null ? [{ torrentFile: previewed, files: choice.files }] : [],
    seeding: torrentMode ? seeding : null,
    uploadLimitKib: torrentMode && Number(uploadLimit) > 0 ? Math.floor(Number(uploadLimit)) : 0,
    inOrder: torrentMode && inOrder,
    endsFirst: torrentMode && endsFirst,
    // The browser's link, unchanged, waits for the user at a local address; one typed or pasted here doesn't (#67, ADR-0006).
    fromBrowser: prefill?.fromBrowser !== undefined && text.trim() === (prefill.links ?? '').trim(),
    // What the browser said that link is, so a web page the server sends instead fails it (#657).
    browserType: prefill?.fromBrowser !== undefined && text.trim() === (prefill.links ?? '').trim() ? prefill.fromBrowser.mime : null,
    startAt: startAtOn ? startAt : null,
    mirrors: mirrorLink !== undefined ? mirrors : [],
    ...over,
  });

  /** Saves the login of each download just added in the system keychain; a refusal is said, and the downloads stay. */
  const rememberLogins = async (results: AddResult[]) => {
    const added = results.flatMap((r) => (r.outcome.kind === 'added' ? [r.outcome.id] : []));
    const refused = await Promise.all(added.map((id) => api.rememberLogin(id).then(() => null, (e: unknown) => toApiError(e).message)));
    const first = refused.find((m) => m !== null);
    if (first) toast.error(`The login wasn’t remembered: ${first}`);
  };

  /** Keeps the user name of each download just added in memory, for its login window (#592). */
  const keepUserNames = (results: AddResult[], userName: string) => {
    const { keepUserName } = useUiStore.getState();
    for (const r of results) {
      const ids = r.outcome.kind === 'added' ? [r.outcome.id] : r.outcome.kind === 'metalinkAdded' ? r.outcome.ids : [];
      for (const id of ids) keepUserName(id, userName);
    }
  };

  /** Saves the trackers of each torrent just added in the system keychain (#472); a refusal is said, and the torrents stay. */
  const rememberTrackersOf = async (results: AddResult[]) => {
    const added = results.flatMap((r) => (r.outcome.kind === 'added' ? [r.outcome.id] : []));
    const refused = await Promise.all(added.map((id) => api.rememberTrackers(id).then(() => null, (e: unknown) => toApiError(e).message)));
    const first = refused.find((m) => m !== null);
    if (first) toast.error(`The trackers weren’t remembered: ${first}`);
  };

  /** Sends `req`; closes when everything was added, otherwise shows what happened to each. */
  const run = async (req: AddRequest, addedBefore: number) => {
    setFormError(null);
    setSubmitting(true);
    try {
      const results: AddResult[] = await api.addDownloads(req);
      // A magnet link added: choosing its files first may help (#460).
      if (req.links.some((l) => linkKind(l) === 'magnet') && results.some((r) => r.outcome.kind === 'added')) useTipStore.getState().request('chooseMagnetFiles');
      // A link from the browser confirmed here: the 3rd of a session asks for the tip to skip this dialog (#546).
      else if (req.fromBrowser && results.some((r) => r.outcome.kind === 'added')) useTipStore.getState().browserLinkAdded();
      if (req.credentials) keepUserNames(results, req.credentials.userName);
      if (remember && hasLogin(req)) await rememberLogins(results);
      if (rememberTrackers && torrentMode) await rememberTrackersOf(results);
      const next = sortOutcome(results, req, addedBefore);
      if (next.conflicts.length === 0 && next.duplicates.length === 0 && next.errors.length === 0) {
        toast.success(next.added === 1 ? 'Download added' : `${plural(next.added, 'download')} added`);
        // The lines left out stay in the box, so nothing is lost (PO decision on #562).
        if (invalid.length > 0) setText(invalid.join('\n'));
        else onClose();
        return;
      }
      if (invalid.length > 0) setText(invalid.join('\n'));
      setOutcome(next);
    } catch (e) {
      setFormError(toApiError(e).message);
    } finally {
      setSubmitting(false);
    }
  };

  /** Continues a stopped download with `source`, its fresh link (#540): nothing new is added. Closes once nothing else is left to answer. */
  const continueStopped = async (source: string, stopped: StoppedDownload) => {
    if (!outcome) return;
    setContinuing(source);
    try {
      await api.useNewLink(stopped.existingId, source);
      const left = { ...outcome, conflicts: outcome.conflicts.filter((c) => c.source !== source) };
      if (left.conflicts.length === 0 && left.duplicates.length === 0 && left.errors.length === 0) {
        toast.success(left.added === 0 ? 'The stopped download continues' : `The stopped download continues, and ${plural(left.added, 'download')} added`);
        onClose();
        return;
      }
      toast.success('The stopped download continues');
      setOutcome(left);
    } catch (e) {
      toast.error(`It couldn’t continue: ${toApiError(e).message}`);
    } finally {
      setContinuing(null);
    }
  };

  const submit = (startPaused: boolean) => {
    if (blocked) return;
    if (preview.data && choice.error !== null) {
      setFormError(choice.error);
      return;
    }
    void run(request({ startPaused }), 0);
  };

  const footer = outcome ? null : (
    <>
      <Button variant="ghost" onClick={onClose}>
        Cancel
      </Button>
      <Button disabled={blocked || submitting} onClick={() => { submit(true); }}>
        Add paused
      </Button>
      <Button variant="primary" busy={submitting} disabled={blocked} onClick={() => { submit(false); }}>
        Start download
      </Button>
    </>
  );

  const fromBrowser = prefill?.fromBrowser;
  // The login: up front for SFTP links, which always need one, else in Advanced options (#249).
  const loginFields = (
    <>
      <div className="grid grid-cols-2 gap-3">
        <Field label="User name">{(p) => <Input {...p} value={userName} onChange={(e) => { setUserName(e.target.value); }} autoComplete="off" />}</Field>
        <Field label="Password" hint="Kept in memory only, unless remembered below.">
          {(p) => <Input {...p} type="password" value={password} onChange={(e) => { setPassword(e.target.value); }} autoComplete="off" />}
        </Field>
      </div>
      {hasSftp ? (
        <div className="grid grid-cols-2 gap-3">
          <Field label="SSH private key" hint="For SFTP links, with the user name above.">
            {(p) => (
              <div className="flex gap-2">
                <Input {...p} value={keyPath} onChange={(e) => { setKeyPath(e.target.value); }} placeholder="None: log in with the password" />
                <Tooltip label="Choose a key">
                  <Button aria-label="Choose a key" onClick={() => void pickKey()}>
                    <KeyRound aria-hidden />
                  </Button>
                </Tooltip>
              </div>
            )}
          </Field>
          <Field label="Key passphrase" hint="Only for a key that has one.">
            {(p) => <Input {...p} type="password" value={passphrase} onChange={(e) => { setPassphrase(e.target.value); }} autoComplete="off" />}
          </Field>
        </div>
      ) : null}
      {userName.trim() || headers.headers.length > 0 || keyPath.trim() ? (
        <Checkbox checked={remember} onChange={setRemember}>
          <span>
            Remember this login in the system keychain
            <span className="block text-fg-muted">The login, headers and key passphrase then come back after Apollo Download Manager restarts. Removing the download forgets them.</span>
          </span>
        </Checkbox>
      ) : null}
    </>
  );

  return (
    <Dialog
      open
      onOpenChange={(o) => { if (!o) onClose(); }}
      title="Add download"
      description={fromBrowser ? 'Sent from your browser. Check the details, then start it.' : 'Paste links, one per line, or choose .torrent files.'}
      className="max-w-2xl"
      footer={
        outcome ? (
          <AddOutcomeFooter
            outcome={outcome}
            submitting={submitting}
            onClose={() => {
              if (outcome.added > 0) toast.success(outcome.added === 1 ? 'Download added' : `${plural(outcome.added, 'download')} added`);
              onClose();
            }}
            onRetry={(over) => void run(request(over), outcome.added)}
            onShow={(id) => {
              showDownload(id);
              onClose();
            }}
          />
        ) : (
          footer
        )
      }
    >
      {outcome ? (
        <AddOutcomeView outcome={outcome} continuing={continuing} onContinue={(source, stopped) => void continueStopped(source, stopped)} />
      ) : (
        <div className="space-y-4">
          {fromBrowser ? (
            <div className="flex items-start gap-2.5 rounded-md bg-accent-soft px-3 py-2 text-xs">
              <Globe className="mt-0.5 size-4 shrink-0 text-accent" aria-hidden />
              <div className="min-w-0">
                <p className="truncate">{fromBrowser.referrer ? `From ${fromBrowser.referrer}` : 'From your browser'}</p>
                <p className="text-fg-muted">
                  {[fromBrowser.fileSize !== null ? formatBytes(fromBrowser.fileSize) : null, fromBrowser.mime].filter(Boolean).join(' · ') || 'The browser didn’t say how large it is.'}
                </p>
              </div>
            </div>
          ) : null}

          {metalinkFiles.length > 0 ? (
            <div className="space-y-2 rounded-lg border border-border p-3">
              <div className="flex items-center justify-between gap-2">
                <p className="text-xs text-fg-muted">{metalinkFiles.length === 1 ? 'One Metalink file. Every file it lists is added.' : `${String(metalinkFiles.length)} Metalink files. Every file each lists is added.`}</p>
                <Button size="sm" variant="ghost" onClick={() => { setMetalinkFiles([]); }}>
                  Use links instead
                </Button>
              </div>
              <ul aria-label="Metalink files" className="max-h-40 space-y-1 overflow-y-auto text-xs">
                {metalinkFiles.map((f) => (
                  <li key={f} className="truncate" title={f}>
                    {baseName(f)}
                  </li>
                ))}
              </ul>
            </div>
          ) : torrentFiles.length > 0 ? (
            <div className="space-y-2 rounded-lg border border-border p-3">
              <div className="flex items-center justify-between gap-2">
                <p className="text-xs text-fg-muted">{torrentFiles.length === 1 ? 'One .torrent file. Choose its files below.' : `${String(torrentFiles.length)} .torrent files. Each is added with all its files.`}</p>
                <Button size="sm" variant="ghost" onClick={() => { setTorrentFiles([]); }}>
                  Use links instead
                </Button>
              </div>
              <ul aria-label="Torrent files" className="max-h-40 space-y-1 overflow-y-auto text-xs">
                {torrentFiles.map((f) => (
                  <li key={f} className="truncate" title={f}>
                    {baseName(f)}
                  </li>
                ))}
              </ul>
              {preview.isError ? (
                <p role="alert" className="text-xs text-danger">
                  {toApiError(preview.error).message}
                </p>
              ) : preview.data ? (
                <div className="space-y-2">
                  <p className="text-xs">
                    <span className="font-medium">{preview.data.contents.name}</span>
                    <span className="text-fg-muted"> · </span>
                    <span className="text-fg-muted">{VERSION_LABEL[preview.data.contents.version]}</span>
                    {preview.data.contents.private ? <span className="text-fg-muted"> · private: no DHT or peer exchange</span> : null}
                  </p>
                  {preview.data.contents.infoHashV1 ? <p className="break-all font-mono text-[11px] text-fg-muted">{preview.data.contents.infoHashV1}</p> : null}
                  {preview.data.duplicate ? (
                    <p className="flex items-center gap-2 rounded-md bg-warning-soft px-3 py-2 text-xs text-warning">
                      <TriangleAlert className="size-4 shrink-0" aria-hidden />
                      This torrent is already in your downloads or history. You’ll be asked what to do when you start.
                    </p>
                  ) : null}
                  <FileTree files={torrentFilesOf} selected={chosen} onChange={setChosenFiles} />
                  <p className="text-xs tabular-nums text-fg-muted">{`${String(chosen.size)} of ${String(torrentFilesOf.length)} files · ${formatBytes(selectedSize(torrentFilesOf, chosen))}`}</p>
                </div>
              ) : null}
            </div>
          ) : (
            <>
              <Field
                label="Links"
                error={
                  expanded.error !== null
                    ? expanded.error
                    : firstInvalid !== undefined
                    ? `${leftOut(invalid.length, links.length > 0)}${linkForDisplay(firstInvalid)}: ${linkProblem(firstInvalid, capabilities) ?? ''}`
                    : tooMany
                      ? `At most ${String(MAX_ADD)} links can be added at once.`
                      : null
                }
                hint={
                  kinds.includes('torrentLink')
                    ? 'Apollo Download Manager fetches the .torrent file first, then adds the torrent.'
                    : pattern !== undefined
                      ? `${String(links.length)} links: ${pattern.first} to ${pattern.last}`
                      : links.length > 1
                      ? `${String(links.length)} links`
                      : 'HTTP, HTTPS, FTP, FTPS and SFTP links, magnet links and links to .torrent files.'
                }
              >
                {(p) => (
                  <Textarea {...p} autoFocus value={text} onChange={(e) => { setText(e.target.value); }} placeholder="https://example.com/file.zip" rows={links.length > 1 ? 5 : 3} />
                )}
              </Field>
              <div className="flex items-center gap-2 text-xs text-fg-muted">
                <Button size="sm" onClick={() => void pickTorrents()}>
                  <FileUp aria-hidden /> Choose .torrent files…
                </Button>
                {metalink.available || !metalink.reason ? (
                  <Button size="sm" disabled={!metalink.available} onClick={() => void pickMetalinks()}>
                    <FileUp aria-hidden /> Choose Metalink files…
                  </Button>
                ) : (
                  // Unavailable for the whole dialog (the engine's capabilities): the tooltip says why.
                  <Tooltip label={metalink.reason} canBeDisabled>
                    <Button size="sm" disabled>
                      <FileUp aria-hidden /> Choose Metalink files…
                    </Button>
                  </Tooltip>
                )}
                <span>or drop .torrent files on the window.</span>
              </div>
            </>
          )}

          <div className="grid grid-cols-2 gap-3">
            <Field
              label="File name"
              hint={
                torrentMode
                  ? 'Torrents keep the names in their metadata.'
                  : links.length > 1
                    ? 'Each link names its own file.'
                    : typedName?.ok && typedName.name !== null && typedName.name !== fileName.trim()
                      ? `Saved as “${typedName.name}”`
                      : fileName.trim() === '' && linkName?.ok && linkName.name !== null
                        ? 'If the server sends a name, that name is used.'
                        : undefined
              }
              error={typedName && !typedName.ok ? 'This name can’t be used for a file.' : null}
            >
              {(p) => (
                <Input
                  {...p}
                  value={fileName}
                  disabled={singleDirect === undefined}
                  onChange={(e) => { setFileName(e.target.value); }}
                  placeholder={singleDirect === undefined ? '' : linkName?.ok && linkName.name !== null ? linkName.name : 'Named by the server'}
                />
              )}
            </Field>
            <Field label="Category">
              {(p) => (
                <Select
                  {...p}
                  value={categoryId}
                  onValueChange={setCategoryId}
                  options={[
                    { value: AUTOMATIC, label: autoCategory ? `Automatic: ${autoCategory.name}` : 'Automatic (by file type)' },
                    ...(categories ?? []).map((c) => ({ value: c.id, label: c.name })),
                  ]}
                />
              )}
            </Field>
          </div>

          <Field
            label="Save to"
            error={missingChosen ? 'This folder doesn’t exist. Choose another, or create it below.' : check.isError ? toApiError(check.error).message : null}
            hint={dest && directory.trim() === '' ? <span>{`Saves to ${dest.directory}`}</span> : undefined}
          >
            {(p) => (
              <div className="flex gap-2">
                <Input {...p} value={directory} onChange={(e) => { setDirectory(e.target.value); }} placeholder="The automatic folder" />
                <Button onClick={() => void browse()}>
                  <FolderOpen aria-hidden /> Browse
                </Button>
              </div>
            )}
          </Field>
          {missingChosen ? (
            <Checkbox checked={createDirectory} onChange={setCreateDirectory}>
              Create this folder
            </Checkbox>
          ) : null}
          {/* Its own start time (#350): it beats the schedule, and a time already past starts it now. */}
          <div className="flex flex-wrap items-center gap-3">
            <Checkbox checked={startAtOn} onChange={setStartAtOn}>
              Start at a chosen time
            </Checkbox>
            {startAtOn ? <StartAtFields value={startAt} onChange={setStartAt} /> : null}
          </div>
          {singleDirect !== undefined && dest?.fileName && (dest.fileExists || dest.partialDownloadExists) ? (
            <p className="flex items-center gap-2 rounded-md bg-warning-soft px-3 py-2 text-xs text-warning">
              <TriangleAlert className="size-4 shrink-0" aria-hidden />
              {`“${dest.fileName}” is already in this folder. You’ll be asked what to do when you start.`}
            </p>
          ) : null}

          {plainFtp !== undefined ? (
            <div className="space-y-1.5">
              <Checkbox checked={requireEncryption} onChange={setRequireEncryption}>
                Require encryption (FTPS)
              </Checkbox>
              {cleartextWarning(plainFtp, requireEncryption) ? (
                <p className="flex items-center gap-2 rounded-md bg-warning-soft px-3 py-2 text-xs text-warning">
                  <TriangleAlert className="size-4 shrink-0" aria-hidden />
                  {cleartextWarning(plainFtp, requireEncryption)}
                </p>
              ) : null}
            </div>
          ) : null}

          {torrentMode ? (
            <div className="space-y-3">
              {/* Always shown for a torrent, never dismissed (PO decision on #520). */}
              <p className="text-xs text-fg-muted">Torrents share: while it downloads, a torrent also uploads pieces to other people, and they can see your IP address.</p>
              {preview.data ? null : (
                <Checkbox checked={chooseFiles} onChange={setChooseFiles}>
                  Choose files before downloading
                </Checkbox>
              )}
              <OrderFields inOrder={inOrder} endsFirst={endsFirst} onInOrder={setInOrder} onEndsFirst={setEndsFirst} />
              <RememberTrackers checked={rememberTrackers} onChange={setRememberTrackers} />
              <div className="flex flex-wrap items-start gap-3">
                <SeedingFields value={seeding} onChange={setSeeding} />
                <Field label="Upload limit (KiB/s)" hint="Empty or 0 means no limit.">
                  {(p) => <Input {...p} type="number" min={0} className="w-28" value={uploadLimit} onChange={(e) => { setUploadLimit(e.target.value); }} />}
                </Field>
              </div>
            </div>
          ) : null}

          {hasSftp ? (
            // PO decision on #249: an SFTP link always needs a login, so it is asked for up front.
            <fieldset className="space-y-3 rounded-lg border border-border bg-surface-2 p-3">
              <legend className="px-1 text-xs font-medium text-fg">Login</legend>
              {loginFields}
            </fieldset>
          ) : null}
          {/* A full-width header with a line above it, so it reads as a section that opens (#348 F). */}
          <button
            type="button"
            className="flex w-full items-center gap-1.5 border-t border-border pt-3 text-left text-[13px] font-semibold text-fg hover:text-accent"
            aria-expanded={advanced}
            aria-controls="add-advanced"
            onClick={() => { setAdvanced((a) => !a); }}
          >
            {advanced ? <ChevronDown className="size-4" aria-hidden /> : <ChevronRight className="size-4" aria-hidden />} Advanced options
          </button>
          {advanced ? (
            <div id="add-advanced" className="space-y-3 rounded-lg border border-border p-3">
              {mirrorLink !== undefined ? (
                <Field label="Mirrors" hint="Other servers with the same file: found in its project's official list, or pasted.">
                  {() => <MirrorPicker link={mirrorLink} chosen={mirrors} onChange={setMirrors} />}
                </Field>
              ) : null}
              <div className="grid grid-cols-2 gap-3">
                <Field label="Connections" hint="Empty uses the performance profile.">
                  {(p) => <Input {...p} type="number" min={1} max={64} value={connections} onChange={(e) => { setConnections(e.target.value); }} />}
                </Field>
                <Field label="Speed limit (KiB/s)" hint="Empty or 0 means no limit.">
                  {(p) => <Input {...p} type="number" min={0} value={speedLimit} onChange={(e) => { setSpeedLimit(e.target.value); }} />}
                </Field>
              </div>
              <Field label="Referrer">{(p) => <Input {...p} value={referrer} onChange={(e) => { setReferrer(e.target.value); }} placeholder="https://example.com/page" />}</Field>
              <Field label="Extra headers" error={headers.error} hint="One per line, like “Cookie: session=…”. Kept in memory only, unless remembered below.">
                {(p) => <Textarea {...p} value={headersText} onChange={(e) => { setHeadersText(e.target.value); }} rows={2} placeholder="Name: value" />}
              </Field>
              {hasSftp ? null : loginFields}
              <Field label="Checksum" error={checksum.error} hint="Checked when the download finishes, like “sha-256=…”.">
                {(p) => <Input {...p} value={checksumText} onChange={(e) => { setChecksumText(e.target.value); }} placeholder="sha-256=hexadecimal digest" className="font-mono text-xs" />}
              </Field>
            </div>
          ) : null}

          {formError ? (
            <p role="alert" className="text-xs text-danger">
              {formError}
            </p>
          ) : null}
        </div>
      )}
    </Dialog>
  );
}
