import { Headline } from './headline';
import { HomeNav } from './home-nav';
import { Prompt } from './prompt';

export function Hero() {
  return (
    <>
      <HomeNav />
      <section className="hero" data-flight="hero">
        <Headline />
        <div className="hero-foot">
          <p>
            Kite is a command line tool for Git. <code>kt</code> saves everything in one go. When the work is
            ready, <code>kt land</code> turns those saves into commits someone can review.
          </p>
          <Prompt />
        </div>
      </section>
    </>
  );
}
