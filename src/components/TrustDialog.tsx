import { ShieldAlert, ShieldCheck } from 'lucide-react'
import { useState } from 'react'
import type { FolderInfo } from '../ipc/workspace'
import { useStore } from '../state/store'
import { closeTrustPrompt, decideTrust, trustPrompt } from '../state/trust'
import { parentOf, workspaceStore } from '../state/workspace'
import { ModalDialog } from './ModalDialog'
import './TrustDialog.css'

/**
 * Asks whether the user trusts the open folders' files: those not trusted
 * yet, or (when all are) every one. Closing it without answering leaves the
 * folders restricted, and it asks again next session.
 */
export function TrustDialog() {
  const prompt = useStore(trustPrompt)
  const info = useStore(workspaceStore).info
  if (!prompt || !info) {
    return null
  }
  const untrusted = info.folders.filter(folder => folder.trust !== 'trusted')
  const folders = untrusted.length > 0 ? untrusted : info.folders
  return (
    <Dialog
      key={folders.map(folder => folder.root).join('\n')}
      folders={folders}
      trusted={untrusted.length === 0}
      requestedBy={prompt.requestedBy}
    />
  )
}

interface DialogProps {
  /** The folders asked about. */
  folders: readonly FolderInfo[]
  /** Whether they're all trusted already. */
  trusted: boolean
  requestedBy: string | null
}

function Dialog({ folders, trusted, requestedBy }: DialogProps) {
  const [parent, setParent] = useState(false)
  const several = folders.length > 1
  const only = folders[0]!
  const parentFolder = parentOf(only.root)
  const roots = folders.map(folder => folder.root)
  const these = several ? 'these folders' : 'this folder'
  const button = (label: string, run: () => void, primary = false) => (
    <button
      type="button"
      className={`dialog__button${primary ? ' dialog__button--primary' : ''}`}
      onClick={run}
    >
      {label}
    </button>
  )

  return (
    <ModalDialog
      title={
        trusted
          ? `You trust the files in ${these}`
          : `Do you trust the authors of the files in ${these}?`
      }
      icon={
        trusted ? (
          <ShieldCheck size={20} aria-hidden="true" />
        ) : (
          <ShieldAlert size={20} aria-hidden="true" />
        )
      }
      onClose={closeTrustPrompt}
      extra={
        !trusted &&
        !several &&
        parentFolder !== only.root && (
          <label className="trust-dialog__parent">
            <input
              type="checkbox"
              checked={parent}
              onChange={event => setParent(event.target.checked)}
            />
            Trust every folder in {parentFolder}
          </label>
        )
      }
      buttons={
        trusted ? (
          <>
            {button('Don’t Trust', () => void decideTrust(false, false, roots))}
            {button('Close', closeTrustPrompt, true)}
          </>
        ) : (
          <>
            {button('Don’t Trust', () => void decideTrust(false, false, roots))}
            {button(
              parent || several ? 'Trust Folders' : 'Trust Folder',
              () => void decideTrust(true, parent, roots),
              true,
            )}
          </>
        )
      }
    >
      {folders.map(folder => (
        <p key={folder.root} className="trust-dialog__folder">
          {folder.root}
        </p>
      ))}
      {requestedBy && !trusted && (
        <p>
          <strong>{requestedBy}</strong> needs {several ? 'the folders' : 'the folder'} to be
          trusted to work.
        </p>
      )}
      <p>
        Language servers, and programs extensions run (such as Git), can run code from{' '}
        {several ? 'a folder' : 'the folder'}: build scripts, hooks, and the commands its settings
        name.{' '}
        {trusted
          ? `They run, as you trust ${several ? 'them' : 'it'}.`
          : `Until you trust ${several ? 'one' : 'it'}, Flareite doesn’t run them there. Editing and everything else work.`}
      </p>
      {!trusted && <p>Trust only folders you got from people you trust.</p>}
    </ModalDialog>
  )
}
