import { LitElement, html, nothing } from 'lit';
import { customElement, state } from 'lit/decorators.js';
import { msg } from '@lit/localize';
import { localized } from '@/features/localization';
import { ThemeController } from '@/features/theme';
import { customizationService } from '@/features/customization';
import { authService } from '../services/auth.service';
import { firstVisiblePath } from '@/shared/access/section-access';
import type { User } from '../types/auth.types';
import logoLight from '@/assets/logo-light.svg';
import logoDark from '@/assets/logo-dark.svg';
import '@/shared/components/ui-button';
import { loginFormStyles } from './login-form.styles';

// Sign-in is a full browser navigation to the backend OIDC entry point;
// the backend sets the session cookie and redirects back to `return_to`.
// Failures arrive as `?login_error=<code>` on this page.

/** Query parameter the backend uses to report a failed sign-in. */
const LOGIN_ERROR_PARAM = 'login_error';

@customElement('login-form')
@localized()
export class LoginForm extends LitElement {
  private theme = new ThemeController(this);

  @state() private isAuthenticated = false;
  @state() private user: User | null = null;
  @state() private error: string | null = null;

  async connectedCallback() {
    super.connectedCallback();
    // Register BEFORE init: the init-time refresh dispatches
    // 'customization-changed', and the first render happens during the
    // await — without the listener already attached, that event is
    // missed and the logo stays on the bundled default until the next
    // customization change.
    window.addEventListener('customization-changed', () =>
      this.requestUpdate()
    );
    this.error = this.takeLoginError();
    await customizationService.init();
    await authService.init();
    this.syncState();
  }

  private syncState(): void {
    const state = authService.getAuthState();
    this.isAuthenticated = state.isAuthenticated;
    this.user = state.user;
  }

  /**
   * Read `login_error` from the URL, localize it and scrub it from the
   * address bar so a refresh (or a shared link) does not replay it.
   */
  private takeLoginError(): string | null {
    const params = new URLSearchParams(window.location.search);
    const code = params.get(LOGIN_ERROR_PARAM);
    if (code === null) {
      return null;
    }
    params.delete(LOGIN_ERROR_PARAM);
    const query = params.toString();
    window.history.replaceState(
      window.history.state,
      '',
      `${window.location.pathname}${query ? `?${query}` : ''}${window.location.hash}`
    );
    return this.describeLoginError(code);
  }

  // Localize by error code; the backend never sends user-facing prose.
  private describeLoginError(code: string): string {
    switch (code) {
      case 'not_admin':
        return msg(
          'Your Kanidm account is not a member of a required admin group.'
        );
      case 'access_denied':
      case 'state_expired':
      case 'auth_failed':
      default:
        return msg('Sign in failed. Please try again.');
    }
  }

  private handleSignIn(): void {
    // Full navigation: the backend starts the OIDC flow and sets the
    // session cookie before redirecting back.
    window.location.assign(authService.loginUrl());
  }

  render() {
    const slot = this.theme.theme === 'dark' ? 'logo-dark' : 'logo-light';
    const logo =
      customizationService.overrideUrl(slot) ??
      (this.theme.theme === 'dark' ? logoDark : logoLight);

    return html`
      <div class="auth-card">
        <div class="brand">
          <img src=${logo} alt="Kanidm" class="logo" />
        </div>

        <div class="panel">
          <h1 class="title">${msg('Welcome to Kanidm')}</h1>
          <p class="subtitle">${msg('Sign in to continue')}</p>

          ${this.isAuthenticated
            ? html`
                <div class="user-info">
                  <span class="user-name"
                    >${this.user?.displayName || this.user?.username}</span
                  >
                </div>
                <div class="actions">
                  <ui-button
                    variant="primary"
                    block
                    @click=${() => {
                      const target = firstVisiblePath(authService.getGroups());
                      window.location.assign(target ?? '/admin/no-access');
                    }}
                  >
                    ${msg('Go to Dashboard')}
                  </ui-button>
                </div>
              `
            : html`
                <div class="actions">
                  <ui-button
                    variant="primary"
                    block
                    @click=${this.handleSignIn}
                  >
                    ${msg('Sign in with Kanidm')}
                  </ui-button>
                </div>
                ${this.error
                  ? html`<p class="error" role="alert">${this.error}</p>`
                  : nothing}
              `}
        </div>
      </div>
    `;
  }

  static styles = loginFormStyles;
}

declare global {
  interface HTMLElementTagNameMap {
    'login-form': LoginForm;
  }
}
