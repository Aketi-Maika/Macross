// SPDX-License-Identifier: MIT
import { createApp } from 'vue'
import App from './App.vue'
import router from './router.js'
import './ui/design.css'

createApp(App).use(router).mount('#app')
