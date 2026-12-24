### Security

- **An agent sees row counts in the access log only for its own calls (#625).** The access log that an agent can read showed how many rows every call returned and how many it kept back: your exports, your health links, the pages you opened and the calls of other agents. Those numbers also count rows that are hidden from the agent, so it could tell that such rows exist. You still see every count on the page.
