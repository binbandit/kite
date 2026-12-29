import { createFileRoute } from '@tanstack/react-router';
import { Descent } from '@/components/home/descent';
import { FlagLine } from '@/components/home/flag-line';
import { Ground } from '@/components/home/ground';
import { Hero } from '@/components/home/hero';
import { Mishaps } from '@/components/home/mishaps';
import { FlightCanvas } from '@/scene/flight-canvas';

export const Route = createFileRoute('/')({
  component: Home,
});

function Home() {
  return (
    <main className="home">
      <FlightCanvas />
      <Hero />
      <FlagLine />
      <Mishaps />
      <Descent />
      <Ground />
    </main>
  );
}
