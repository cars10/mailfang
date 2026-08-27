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
  let searchTimeout: number | null = null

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

  const fetchEmails = async (page: number, append: boolean) => {
    if (loading.value) return

    loading.value = true
    const search = searchStore.query.trim()
    const recipient = route.params.recipient as string | undefined

    try {
      const response = recipient
        ? await apiClient.inboxByRecipient(recipient, page, search)
        : await apiClient.inbox(page, search)
      emails.value = append
        ? [...emails.value, ...response.emails]
        : response.emails
      emailsRecipient.value = recipient
      counts.value = response.counts
      currentPage.value = response.pagination.page
      hasNextPage.value =
        response.pagination.page < response.pagination.total_pages
    } catch (err) {
      if (recipient && err instanceof ApiError && err.status === 404) {
        router.replace({ path: '/emails/inbox', query: route.query })
        return
      }
      console.error('Failed to fetch emails:', err)
    } finally {
      loading.value = false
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

  const handleNewMail = async (
    email: EmailListRecord,
    recipients?: string[]
  ) => {
    const existingIds = new Set(emails.value.map(e => e.id))
    if (existingIds.has(email.id)) return

    const currentRecipient = route.params.recipient as string | undefined

    if (searchStore.query) {
      const search = searchStore.query.trim()
      try {
        const response = currentRecipient
          ? await apiClient.inboxByRecipient(currentRecipient, 1, search)
          : await apiClient.inbox(1, search)

        const emailInResults = response.emails.some(e => e.id === email.id)

        if (emailInResults) {
          emails.value = [email, ...emails.value]
        }

        counts.value = response.counts
      } catch (err) {
        console.error('Failed to check', err)
      }

      return
    } else {
      fetchSidebar()
    }

    if (!currentRecipient) {
      emails.value = [email, ...emails.value]
      return
    }

    if (recipients && recipients.includes(currentRecipient)) {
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
    fetchSidebar()

    const index = emails.value.findIndex(e => e.id === emailId)
    if (index !== -1) emails.value.splice(index, 1)
  }

  onMounted(() => {
    fetchInitialMails()

    if (!reducedMode.value) {
      useWebSocket(
        {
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

  watch(
    () => searchStore.query,
    () => {
      if (searchTimeout) {
        clearTimeout(searchTimeout)
      }
      searchTimeout = setTimeout(() => {
        fetchInitialMails()
      }, 300)
    }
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
