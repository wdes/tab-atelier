// SPDX-License-Identifier: MPL-2.0

import { defineAsyncComponent } from 'vue'
import DiffLoadError from './DiffLoadError.vue'

const AsyncDiffBlock = defineAsyncComponent({
  loader: () => import('./DiffBlock.vue'),
  errorComponent: DiffLoadError,
  onError(_error, retry, fail, attempts) {
    if (attempts <= 1) {
      retry()
      return
    }
    fail()
  },
})

export default AsyncDiffBlock
