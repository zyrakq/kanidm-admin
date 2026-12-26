// Vite entry module (referenced from index.html). The URLPattern
// polyfill must be imported before app-component and its routes use
// URLPattern; the app shell mounts <app-component> from index.html.
import 'urlpattern-polyfill';
import './app-component.ts';
