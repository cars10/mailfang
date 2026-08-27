type EmailRoute = {
  name: 'inbox-email' | 'recipient-email'
  params: { id: string; recipient?: string }
}

export const emailRoute = (id: string, recipient?: string): EmailRoute =>
  recipient
    ? { name: 'recipient-email', params: { recipient, id } }
    : { name: 'inbox-email', params: { id } }
