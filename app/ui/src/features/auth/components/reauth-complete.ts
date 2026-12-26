import { LitElement, html } from 'lit';
import { customElement } from 'lit/decorators.js';
import { msg } from '@lit/localize';
import { localized } from '@/features/localization';

// Landing page for the OIDC flows that finish away from the app's normal
// routes: `/reauth-complete?ok=1` (step-up succeeded) and
// `/reauth-complete?error=<code>` (step-up failed).
//
// * Opened as a popup: hand the outcome to the opener window with a
//   same-origin postMessage and close.
// * Opened directly (popup blocked / bookmark): replace the location with
//   the welcome page, carrying only a whitelisted-looking error code as a
//   query parameter.
//
// The query values are never rendered into the DOM — they are only used to
// build a postMessage payload and a URL the browser navigates to, so a
// crafted value cannot inject markup.

/** Message type the opener (auth service) listens for. */
const REAUTH_MESSAGE_TYPE = 'kanidm-reauth';

@customElement('reauth-complete')
@localized()
export class ReauthComplete extends LitElement {
  connectedCallback(): void {
    super.connectedCallback();
    this.finish();
  }

  private finish(): void {
    const params = new URLSearchParams(window.location.search);
    const ok = params.get('ok') === '1';
    const error = params.get('error');

    if (window.opener) {
      window.opener.postMessage(
        { type: REAUTH_MESSAGE_TYPE, ok, error: error ?? null },
        window.location.origin
      );
      // Give the message a tick to leave before the window goes away.
      window.setTimeout(() => window.close(), 50);
      return;
    }

    window.location.replace(
      ok ? '/' : `/?login_error=${encodeURIComponent(error ?? 'auth_failed')}`
    );
  }

  render() {
    return html`<div class="reauth-complete">
      <p>${msg('Re-authentication finished. This window can be closed.')}</p>
    </div>`;
  }

  static styles = [];
}

declare global {
  interface HTMLElementTagNameMap {
    'reauth-complete': ReauthComplete;
  }
}
