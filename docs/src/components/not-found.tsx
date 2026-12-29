import { Link } from '@tanstack/react-router';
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
          There is nothing at this address. Try the{' '}
          <Link to="/docs/$" params={{ _splat: '' }}>
            docs
          </Link>
          , or go back to the <Link to="/">start</Link>.
        </p>
      </section>
    </main>
  );
}
