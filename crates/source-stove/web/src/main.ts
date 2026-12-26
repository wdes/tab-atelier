// SPDX-License-Identifier: MPL-2.0

import { createApp } from 'vue'
import 'bootstrap/dist/css/bootstrap.min.css'
import 'bootstrap/dist/js/bootstrap.bundle.min.js'
import '@git-diff-view/vue/styles/diff-view.css'
import './style.css'
import App from './App.vue'
import { initTheme } from './theme'

initTheme()
createApp(App).mount('#app')
