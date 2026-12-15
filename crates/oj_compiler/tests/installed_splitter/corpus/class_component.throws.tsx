import { createFileRoute } from '@tanstack/react-router'
import React from 'react'
class Page extends React.Component { render() { return <div/> } }
class ErrView extends React.Component { render() { return <p/> } }
export const Route = createFileRoute('/x')({
  component: Page,
  errorComponent: ErrView,
})
