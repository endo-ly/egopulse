import { Button } from "../shared/ui/Button";
import { Input } from "../shared/ui/form";
import { Modal } from "../shared/ui/Modal";

export interface AuthModalProps {
  message: string;
  token: string;
  onTokenChange: (value: string) => void;
  onSubmit: () => void;
}

export function AuthModal({
  message,
  token,
  onTokenChange,
  onSubmit,
}: AuthModalProps) {
  return (
    <Modal open={true} onClose={() => undefined} labelledBy="auth-modal-title">
      <form
        className="modal-body"
        onSubmit={(event) => {
          event.preventDefault();
          onSubmit();
        }}
      >
        <div className="modal-header">
          <h2 id="auth-modal-title" className="section-heading">Web Access Token</h2>
          <p>{message}</p>
        </div>
        <label className="modal-field">
          <span>Auth Token</span>
          <Input
            type="password"
            value={token}
            autoFocus
            onChange={(event) => onTokenChange(event.target.value)}
          />
        </label>
        <div className="modal-footer">
          <span>Stored locally in this browser only.</span>
          <Button variant="primary" type="submit">
            Unlock
          </Button>
        </div>
      </form>
    </Modal>
  );
}
