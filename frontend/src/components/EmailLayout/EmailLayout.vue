<template>
  <div class="flex flex-row h-full relative">
    <EmailSidebar v-if="!reducedMode" :counts="counts" />

    <EmailList
      v-if="!reducedMode"
      :emails="emails"
      :loading="loading"
      @load-more="fetchNextPage"
    />

    <div class="grow min-h-0 flex flex-col relative">
      <RouterView />
    </div>
  </div>
</template>

<script setup lang="ts">
  import { ref, onMounted, watch, computed } from 'vue'
  import { useWebSocket } from '@/composables/useWebSocket'
  import { apiClient } from '@/api/client'
  import { useSearchStore } from '@/stores/Search'
  import type { EmailListRecord, EmailCounts } from '@/types/email'
  import EmailSidebar from './EmailSidebar.vue'
  import EmailList from './EmailList.vue'
  import { useRoute, useRouter } from 'vue-router'
  import { ApiError } from '@/api/client'
  import { emailRoute } from '@/helpers/emailRoute'
  import { debounce } from '@/utils/debounce'

  const searchStore = useSearchStore()
  const route = useRoute()
  const router = useRouter()
  const emails = ref<EmailListRecord[]>([])
  const emailsRecipient = ref<string | undefined>(undefined)
  const counts = ref<EmailCounts>({
    inbox: 0,
    unread: 0,
    recipients: [],
  })
  const loading = ref(false)
  const currentPage = ref(1)
  const hasNextPage = ref(false)
  // Responses from superseded requests (older search, other inbox) are dropped.
  let latestRequest = 0

  const reducedMode = computed(() => {
    const searchParams = new URLSearchParams(window.location.search)
    return searchParams.get('reduced') === 'true'
  })

  const fetchSidebar = async () => {
    try {
      counts.value = await apiClient.getCounts()
    } catch (err) {
      console.error('Failed to fetch counts:', err)
    }
  }

  const fetchSidebarDebounced = debounce(fetchSidebar, 300)

  const fetchEmails = async (page: number, append: boolean) => {
    if (append && loading.value) return

    const request = ++latestRequest
    loading.value = true
    const search = searchStore.query.trim()
    const recipient = route.params.recipient as string | undefined

    try {
      const response = recipient
        ? await apiClient.inboxByRecipient(recipient, page, search)
        : await apiClient.inbox(page, search)
      if (request !== latestRequest) return
      emails.value = append
        ? [...emails.value, ...response.emails]
        : response.emails
      emailsRecipient.value = recipient
      counts.value = response.counts
      currentPage.value = response.pagination.page
      hasNextPage.value =
        response.pagination.page < response.pagination.total_pages
    } catch (err) {
      if (request !== latestRequest) return
      if (recipient && err instanceof ApiError && err.status === 404) {
        router.replace({ path: '/emails/inbox', query: route.query })
        return
      }
      console.error('Failed to fetch emails:', err)
    } finally {
      if (request === latestRequest) loading.value = false
    }
  }

  const openFirstEmailIfNoneSelected = () => {
    if (route.params.id) return
    if (loading.value) return

    const recipient = route.params.recipient as string | undefined
    if (emailsRecipient.value !== recipient) return

    const first = emails.value[0]
    if (!first) return

    router.replace({ ...emailRoute(first.id, recipient), query: route.query })
  }

  const fetchInitialMails = async () => {
    await fetchEmails(1, false)
  }

  const fetchNextPage = async () => {
    if (!hasNextPage.value) return

    const nextPage = currentPage.value + 1
    await fetchEmails(nextPage, true)
  }

  // New mails that arrived while a search is active; checked in one batch.
  const pendingSearchMails: EmailListRecord[] = []

  // shortcut: only page 1 of the search is checked, so in a burst of more than
  // one page of matching mails the older ones appear only after a refetch.
  const checkPendingSearchMails = debounce(async () => {
    const pending = pendingSearchMails.splice(0)
    const recipient = route.params.recipient as string | undefined
    const search = searchStore.query.trim()
    try {
      const response = recipient
        ? await apiClient.inboxByRecipient(recipient, 1, search)
        : await apiClient.inbox(1, search)
      const matching = new Set(response.emails.map(e => e.id))
      const added = pending
        .filter(
          e => matching.has(e.id) && !emails.value.some(x => x.id === e.id)
        )
        .reverse()
      if (added.length) emails.value = [...added, ...emails.value]
      counts.value = response.counts
    } catch (err) {
      console.error('Failed to check new mails against search:', err)
    }
  }, 300)

  const handleNewMail = (email: EmailListRecord, recipients?: string[]) => {
    if (emails.value.some(e => e.id === email.id)) return

    if (searchStore.query.trim()) {
      pendingSearchMails.push(email)
      checkPendingSearchMails()
      return
    }

    fetchSidebarDebounced()

    const currentRecipient = route.params.recipient as string | undefined
    if (!currentRecipient || recipients?.includes(currentRecipient)) {
      emails.value = [email, ...emails.value]
    }
  }

  const handleEmailRead = (email: EmailListRecord) => {
    const index = emails.value.findIndex(e => e.id === email.id)
    if (index !== -1) {
      counts.value.unread = Math.max(0, counts.value.unread - 1)
      emails.value[index] = email
    }
  }

  const handleEmailDeleted = (emailId: string) => {
    fetchSidebarDebounced()

    const index = emails.value.findIndex(e => e.id === emailId)
    if (index !== -1) emails.value.splice(index, 1)
  }

  onMounted(() => {
    fetchInitialMails()

    if (!reducedMode.value) {
      let connectedBefore = false
      useWebSocket(
        {
          // Events sent while disconnected are lost, so resync after a reconnect.
          onOpen: () => {
            if (connectedBefore) fetchInitialMails()
            connectedBefore = true
          },
          onMessage: event => {
            try {
              const message = JSON.parse(event.data)
              if (message.event === 'new_mail' && message.email) {
                handleNewMail(message.email, message.recipients)
              } else if (message.event === 'email_read' && message.email) {
                handleEmailRead(message.email)
              } else if (
                message.event === 'email_deleted' &&
                message.email_id
              ) {
                handleEmailDeleted(message.email_id)
              }
            } catch (err) {
              console.error('Failed to parse websocket message:', err)
            }
          },
        },
        {
          autoConnect: true,
        }
      )
    }
  })

  const fetchInitialMailsDebounced = debounce(fetchInitialMails, 300)

  watch(
    () => searchStore.query,
    () => fetchInitialMailsDebounced()
  )

  watch(
    () => route.params.recipient,
    () => {
      searchStore.query = ''
      fetchInitialMails()
    }
  )

  watch(
    [
      () => route.params.id,
      () => route.params.recipient,
      () => emails.value[0]?.id,
      loading,
    ],
    openFirstEmailIfNoneSelected
  )

  watch(
    () => counts.value.unread,
    unread => {
      if (unread > 0) {
        document.title = `(${unread}) MailFang`
      } else {
        document.title = 'MailFang'
      }
    },
    { immediate: true }
  )
</script>
