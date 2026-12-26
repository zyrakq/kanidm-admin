import { LitElement, html, nothing } from 'lit';
import { customElement, state } from 'lit/decorators.js';
import { msg } from '@lit/localize';
import { localized } from '@/features/localization';
import { authService } from '../services/auth.service';
import '@/shared/components/ui-button';
import { reauthModalStyles } from './reauth-modal.styles';

// Global step-up modal. The auth service opens it via the
// 'auth-step-up-open' window event and awaits the user's decision through
// authService.confirmStepUp / cancelStepUp. Confirming starts the Kanidm
// re-authentication popup (the service owns that flow); the modal itself
// only collects the decision, so it closes as soon as one is made.

@customElement('reauth-modal')
@localized()
export class ReauthModal extends LitElement {
  @state() private isOpen = false;

  connectedCallback(): void {
    super.connectedCallback();
    window.addEventListener('auth-step-up-open', this.handleStepUpRequest);
    window.addEventListener('keydown', this.handleKeyDown);
  }

  disconnectedCallback(): void {
    super.disconnectedCallback();
    window.removeEventListener('auth-step-up-open', this.handleStepUpRequest);
    window.removeEventListener('keydown', this.handleKeyDown);
    document.body.style.overflow = '';
  }

  private handleStepUpRequest = (): void => {
    this.open();
  };

  private open(): void {
    this.isOpen = true;
    document.body.style.overflow = 'hidden';
  }

  private close(): void {
    this.isOpen = false;
    document.body.style.overflow = '';
  }

  private handleKeyDown = (e: KeyboardEvent): void => {
    if (e.key === 'Escape' && this.isOpen) {
      this.handleCancel();
    }
  };

  private handleOverlayClick(e: MouseEvent): void {
    if (e.target === e.currentTarget) {
      this.handleCancel();
    }
  }

  private handleCancel(): void {
    this.close();
    authService.cancelStepUp();
  }

  private handleConfirm(): void {
    // The service opens the Kanidm popup and retries the operation once
    // re-authentication succeeded or cancelled, so the modal is done here.
    this.close();
    authService.confirmStepUp();
  }

  render() {
    if (!this.isOpen) {
      return nothing;
    }

    return html`
      <div
        class="modal-overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby="reauth-modal-title"
        @click=${this.handleOverlayClick}
      >
        <div class="modal-card">
          <div class="modal-header">
            <span class="modal-title" id="reauth-modal-title"
              >${msg('Elevated access required')}</span
            >
          </div>
          <div class="modal-content">
            <p class="modal-message">
              ${msg(
                'This operation requires a recent sign-in. Kanidm will ask you to re-authenticate in a separate window before the change is applied.'
              )}
            </p>
            <div class="actions">
              <ui-button @click=${this.handleCancel}>
                ${msg('Cancel')}
              </ui-button>
              <ui-button variant="primary" @click=${this.handleConfirm}>
                ${msg('Re-authenticate with Kanidm')}
              </ui-button>
            </div>
          </div>
        </div>
      </div>
    `;
  }

  static styles = reauthModalStyles;
}

declare global {
  interface HTMLElementTagNameMap {
    'reauth-modal': ReauthModal;
  }
}
