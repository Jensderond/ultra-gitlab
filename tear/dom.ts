/** A DOM for React hooks in-process. Import before anything that touches `window`. */
import { GlobalRegistrator } from '@happy-dom/global-registrator';

if (!GlobalRegistrator.isRegistered) GlobalRegistrator.register({ url: 'http://localhost/' });
(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
