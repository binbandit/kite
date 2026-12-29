import { FlightCanvas } from '@/scene/flight-canvas';
import { HomeNav } from './home/home-nav';

export function NotFound() {
  return (
    <main className="home">
      <FlightCanvas />
      <HomeNav />
      <section className="lost" data-flight="lost">
        <h1>That page crashed.</h1>
        <p>
          {/* Plain links, so the browser leaves this page even when the scene keeps it busy. */}
          There is nothing at this address. Try the <a href={`${import.meta.env.BASE_URL}docs`}>docs</a>, or
          go back to the <a href={import.meta.env.BASE_URL}>start</a>.
        </p>
      </section>
    </main>
  );
}
