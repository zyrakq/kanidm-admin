import { css } from 'lit';

export const reauthModalStyles = css`
  :host {
    display: block;
  }

  .modal-overlay {
    position: fixed;
    top: 0;
    left: 0;
    right: 0;
    bottom: 0;
    background: var(--theme-overlay-bg);
    backdrop-filter: blur(var(--theme-overlay-blur));
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 10000;
    padding: 1rem;
    animation: fadeIn 0.2s ease-out;
  }

  @keyframes fadeIn {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }

  .modal-card {
    background: var(--theme-color-surface-elevated);
    border: 1px solid var(--theme-color-border);
    border-radius: var(--theme-radius-xl);
    box-shadow: var(--theme-elevation-3), var(--theme-highlight);
    max-width: 420px;
    width: 100%;
    display: flex;
    flex-direction: column;
    animation: slideUp 0.3s ease-out;
    transition:
      background-color 0.2s ease,
      box-shadow 0.2s ease;
  }

  @keyframes slideUp {
    from {
      transform: translateY(20px);
      opacity: 0;
    }
    to {
      transform: translateY(0);
      opacity: 1;
    }
  }

  .modal-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 1.25rem 1.5rem;
    border-bottom: 1px solid var(--theme-color-border);
    transition: border-color 0.2s ease;
  }

  .modal-title {
    font-size: 1.125rem;
    font-weight: 600;
    color: var(--theme-color-text-primary);
    transition: color 0.2s ease;
  }

  .modal-content {
    padding: 1.5rem;
  }

  .modal-message {
    margin: 0 0 1.25rem 0;
    color: var(--theme-color-text-primary);
    font-size: 0.9375rem;
    line-height: 1.6;
    transition: color 0.2s ease;
  }

  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.75rem;
  }
`;
