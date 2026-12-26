import { useRef, useState, type ChangeEvent } from "react";

import { deleteAgentAvatar, putAgentAvatar } from "../../shared/api/agents";
import { useMenu } from "../../shared/hooks/useMenu";
import { AgentAvatar } from "../../shared/ui/AgentAvatar";
import { CAMERA_ICON } from "../../shared/ui/icons";
import { Spinner } from "../../shared/ui/Spinner";
import { AvatarCropModal } from "./AvatarCropModal";

export interface AgentAvatarEditorProps {
  agentId: string;
  label: string;
  avatarUrl: string | undefined;
  authToken: string;
  /** Called after an upload or removal so the agent list can refresh. */
  onChanged: () => void;
}

/**
 * The agent's picture, which is also the button that changes it. Without a
 * picture there is only one thing to do, so it goes straight to the file picker.
 */
export function AgentAvatarEditor({ agentId, label, avatarUrl, authToken, onChanged }: AgentAvatarEditorProps) {
  const menu = useMenu();
  const [file, setFile] = useState<File | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const pickFile = () => {
    menu.close();
    fileInputRef.current?.click();
  };

  const handleFileChange = (event: ChangeEvent<HTMLInputElement>) => {
    const picked = event.target.files?.[0];
    event.target.value = "";
    if (!picked) return;
    setError(null);
    setFile(picked);
  };

  const save = async (change: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await change();
      onChanged();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      // The message is shown under the picture, so the dialog closes on failure too.
      setFile(null);
      setBusy(false);
    }
  };

  const remove = () => {
    menu.close();
    void save(() => deleteAgentAvatar(agentId, authToken));
  };

  return (
    <div className="avatar-editor" ref={menu.rootRef}>
      <button
        ref={menu.triggerRef}
        type="button"
        className="avatar-editor-trigger"
        aria-label={`Change ${label}'s picture`}
        aria-haspopup={avatarUrl ? "menu" : undefined}
        aria-expanded={avatarUrl ? menu.open : undefined}
        title="Change picture"
        disabled={busy}
        onClick={() => (avatarUrl ? menu.toggle() : pickFile())}
      >
        <AgentAvatar name={label} url={avatarUrl} size="lg" />
        <span className="avatar-editor-badge" aria-hidden="true">
          {busy ? <Spinner size="sm" /> : CAMERA_ICON}
        </span>
      </button>
      {menu.open && (
        <div
          ref={menu.menuRef}
          className="menu avatar-editor-menu"
          role="menu"
          aria-label="Picture"
          onKeyDown={menu.onKeyDown}
        >
          <button type="button" role="menuitem" onClick={pickFile}>
            Upload new picture…
          </button>
          <button type="button" role="menuitem" className="danger" onClick={remove}>
            Remove picture
          </button>
        </div>
      )}
      {error && (
        <p className="avatar-editor-error danger" role="alert">
          {error}
        </p>
      )}
      <input ref={fileInputRef} type="file" accept="image/*" hidden onChange={handleFileChange} />
      {file && (
        <AvatarCropModal
          file={file}
          onCancel={() => setFile(null)}
          onApply={(blob) => save(() => putAgentAvatar(agentId, blob, authToken))}
        />
      )}
    </div>
  );
}
